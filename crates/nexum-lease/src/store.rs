//! `LeaseStoreBackend` トレイトおよびバックエンド実装（`InMemoryLeaseStore` / `SqliteLeaseStore` / `PostgresLeaseStore`）。

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use nexum_contracts::{
    LeaseConflictPolicy, LeaseKey, LeaseQueueSnapshot, LeaseRecord, LeaseState, LeaseToken,
};
use nexum_storage::{
    LeaseAcquireOutcome, LeaseAcquireRequest, LeaseGraceOutcome, LeaseInvalidation,
    LeaseListFilter, LeaseRecoveryOutcome, LeaseReleaseOutcome, LeaseRevokeOutcome,
    LeaseTickOutcome, PostgresSharedStorage, SqliteStorage,
};
use tokio::sync::Mutex;

use crate::LeaseError;
use crate::scope::{scopes_conflict, select_promotable_indices, validate_scope};

/// 排他リース永続化バックエンド抽象トレイト（SQLite / PostgreSQL / InMemory を透過切替）。
#[async_trait]
pub trait LeaseStoreBackend: Send + Sync {
    async fn acquire(
        &self,
        req: &LeaseAcquireRequest,
        now_ms: u64,
    ) -> Result<LeaseAcquireOutcome, LeaseError>;

    async fn heartbeat(
        &self,
        token: &LeaseToken,
        key: Option<&LeaseKey>,
        extend_ttl_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<LeaseRecord, LeaseError>;

    async fn release(
        &self,
        lease_id: &str,
        expected_epoch: Option<u64>,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseReleaseOutcome, LeaseError>;

    async fn revoke(
        &self,
        lease_id: &str,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseRevokeOutcome, LeaseError>;

    async fn mark_grace_period(
        &self,
        lease_id: &str,
        now_ms: u64,
    ) -> Result<LeaseGraceOutcome, LeaseError>;

    async fn tick(&self, now_ms: u64) -> Result<LeaseTickOutcome, LeaseError>;

    async fn get_lease(&self, lease_id: &str) -> Result<Option<LeaseRecord>, LeaseError>;

    async fn list_leases(&self, filter: &LeaseListFilter) -> Result<Vec<LeaseRecord>, LeaseError>;

    async fn get_queue_snapshot(
        &self,
        target_id: &str,
        os_user: &str,
    ) -> Result<LeaseQueueSnapshot, LeaseError>;

    async fn verify_fence(&self, key: &LeaseKey, token: &LeaseToken) -> Result<(), LeaseError>;

    async fn recover_owner_leases_on_startup(
        &self,
        owner_daemon_id: &str,
        now_ms: u64,
    ) -> Result<LeaseRecoveryOutcome, LeaseError>;

    async fn set_conflict_attention_id(
        &self,
        lease_id: &str,
        attention_id: &str,
        now_ms: u64,
    ) -> Result<bool, LeaseError>;
}

// -----------------------------------------------------------------------------
// SQLite バックエンド実装
// -----------------------------------------------------------------------------

/// `nexum_storage::SqliteStorage` へ委譲する `LeaseStoreBackend` 実装。
#[derive(Clone, Debug)]
pub struct SqliteLeaseStore {
    storage: SqliteStorage,
}

impl SqliteLeaseStore {
    pub fn new(storage: SqliteStorage) -> Self {
        Self { storage }
    }

    pub fn storage(&self) -> &SqliteStorage {
        &self.storage
    }
}

#[async_trait]
impl LeaseStoreBackend for SqliteLeaseStore {
    async fn acquire(
        &self,
        req: &LeaseAcquireRequest,
        now_ms: u64,
    ) -> Result<LeaseAcquireOutcome, LeaseError> {
        Ok(self.storage.acquire_lease(req, now_ms).await?)
    }

    async fn heartbeat(
        &self,
        token: &LeaseToken,
        key: Option<&LeaseKey>,
        extend_ttl_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<LeaseRecord, LeaseError> {
        Ok(self
            .storage
            .heartbeat_lease(token, key, extend_ttl_ms, now_ms)
            .await?)
    }

    async fn release(
        &self,
        lease_id: &str,
        expected_epoch: Option<u64>,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseReleaseOutcome, LeaseError> {
        Ok(self
            .storage
            .release_lease(lease_id, expected_epoch, reason, now_ms)
            .await?)
    }

    async fn revoke(
        &self,
        lease_id: &str,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseRevokeOutcome, LeaseError> {
        Ok(self.storage.revoke_lease(lease_id, reason, now_ms).await?)
    }

    async fn mark_grace_period(
        &self,
        lease_id: &str,
        now_ms: u64,
    ) -> Result<LeaseGraceOutcome, LeaseError> {
        Ok(self
            .storage
            .mark_lease_grace_period(lease_id, now_ms)
            .await?)
    }

    async fn tick(&self, now_ms: u64) -> Result<LeaseTickOutcome, LeaseError> {
        Ok(self.storage.tick_leases(now_ms).await?)
    }

    async fn get_lease(&self, lease_id: &str) -> Result<Option<LeaseRecord>, LeaseError> {
        Ok(self.storage.get_lease(lease_id).await?)
    }

    async fn list_leases(&self, filter: &LeaseListFilter) -> Result<Vec<LeaseRecord>, LeaseError> {
        Ok(self.storage.list_leases(filter).await?)
    }

    async fn get_queue_snapshot(
        &self,
        target_id: &str,
        os_user: &str,
    ) -> Result<LeaseQueueSnapshot, LeaseError> {
        Ok(self
            .storage
            .get_lease_queue_snapshot(target_id, os_user)
            .await?)
    }

    async fn verify_fence(&self, key: &LeaseKey, token: &LeaseToken) -> Result<(), LeaseError> {
        Ok(self.storage.verify_lease_fence(key, token).await?)
    }

    async fn recover_owner_leases_on_startup(
        &self,
        owner_daemon_id: &str,
        now_ms: u64,
    ) -> Result<LeaseRecoveryOutcome, LeaseError> {
        Ok(self
            .storage
            .recover_owner_leases_on_startup(owner_daemon_id, now_ms)
            .await?)
    }

    async fn set_conflict_attention_id(
        &self,
        lease_id: &str,
        attention_id: &str,
        now_ms: u64,
    ) -> Result<bool, LeaseError> {
        Ok(self
            .storage
            .set_lease_conflict_attention_id(lease_id, attention_id, now_ms)
            .await?)
    }
}

// -----------------------------------------------------------------------------
// PostgreSQL 共有台帳バックエンド実装
// -----------------------------------------------------------------------------

/// `nexum_storage::PostgresSharedStorage` へ委譲する `LeaseStoreBackend` 実装。
#[derive(Clone, Debug)]
pub struct PostgresLeaseStore {
    storage: PostgresSharedStorage,
}

impl PostgresLeaseStore {
    pub fn new(storage: PostgresSharedStorage) -> Self {
        Self { storage }
    }

    pub fn storage(&self) -> &PostgresSharedStorage {
        &self.storage
    }
}

#[async_trait]
impl LeaseStoreBackend for PostgresLeaseStore {
    async fn acquire(
        &self,
        req: &LeaseAcquireRequest,
        now_ms: u64,
    ) -> Result<LeaseAcquireOutcome, LeaseError> {
        Ok(self.storage.acquire_lease(req, now_ms).await?)
    }

    async fn heartbeat(
        &self,
        token: &LeaseToken,
        key: Option<&LeaseKey>,
        extend_ttl_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<LeaseRecord, LeaseError> {
        Ok(self
            .storage
            .heartbeat_lease(token, key, extend_ttl_ms, now_ms)
            .await?)
    }

    async fn release(
        &self,
        lease_id: &str,
        expected_epoch: Option<u64>,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseReleaseOutcome, LeaseError> {
        Ok(self
            .storage
            .release_lease(lease_id, expected_epoch, reason, now_ms)
            .await?)
    }

    async fn revoke(
        &self,
        lease_id: &str,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseRevokeOutcome, LeaseError> {
        Ok(self.storage.revoke_lease(lease_id, reason, now_ms).await?)
    }

    async fn mark_grace_period(
        &self,
        lease_id: &str,
        now_ms: u64,
    ) -> Result<LeaseGraceOutcome, LeaseError> {
        Ok(self
            .storage
            .mark_lease_grace_period(lease_id, now_ms)
            .await?)
    }

    async fn tick(&self, now_ms: u64) -> Result<LeaseTickOutcome, LeaseError> {
        Ok(self.storage.tick_leases(now_ms).await?)
    }

    async fn get_lease(&self, lease_id: &str) -> Result<Option<LeaseRecord>, LeaseError> {
        Ok(self.storage.get_lease(lease_id).await?)
    }

    async fn list_leases(&self, filter: &LeaseListFilter) -> Result<Vec<LeaseRecord>, LeaseError> {
        Ok(self.storage.list_leases(filter).await?)
    }

    async fn get_queue_snapshot(
        &self,
        target_id: &str,
        os_user: &str,
    ) -> Result<LeaseQueueSnapshot, LeaseError> {
        Ok(self
            .storage
            .get_lease_queue_snapshot(target_id, os_user)
            .await?)
    }

    async fn verify_fence(&self, key: &LeaseKey, token: &LeaseToken) -> Result<(), LeaseError> {
        Ok(self.storage.verify_lease_fence(key, token).await?)
    }

    async fn recover_owner_leases_on_startup(
        &self,
        owner_daemon_id: &str,
        now_ms: u64,
    ) -> Result<LeaseRecoveryOutcome, LeaseError> {
        Ok(self
            .storage
            .recover_owner_leases_on_startup(owner_daemon_id, now_ms)
            .await?)
    }

    async fn set_conflict_attention_id(
        &self,
        lease_id: &str,
        attention_id: &str,
        now_ms: u64,
    ) -> Result<bool, LeaseError> {
        Ok(self
            .storage
            .set_lease_conflict_attention_id(lease_id, attention_id, now_ms)
            .await?)
    }
}

// -----------------------------------------------------------------------------
// インメモリバックエンド実装（単体検証・決定論的エンジンテスト用）
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StoredLease {
    record: LeaseRecord,
    queue_order: u64,
}

#[derive(Debug, Default)]
struct InMemoryState {
    target_allow_subscopes: HashMap<String, bool>,
    fencing_counters: BTreeMap<(String, String), u64>,
    next_queue_order: HashMap<(String, String), u64>,
    leases: HashMap<String, StoredLease>,
}

impl InMemoryState {
    fn promote_principal(
        &mut self,
        target_id: &str,
        os_user: &str,
        now_ms: u64,
    ) -> (Vec<LeaseRecord>, u64) {
        let mut active_scopes: Vec<String> = Vec::new();
        let mut queued_entries: Vec<(u64, String, String)> = Vec::new();

        for stored in self.leases.values() {
            if stored.record.key.target_id != target_id || stored.record.key.os_user != os_user {
                continue;
            }
            match stored.record.state {
                LeaseState::Active | LeaseState::GracePeriod => {
                    active_scopes.push(stored.record.key.scope.clone());
                }
                LeaseState::Queued => {
                    queued_entries.push((
                        stored.queue_order,
                        stored.record.lease_id.clone(),
                        stored.record.key.scope.clone(),
                    ));
                }
                _ => {}
            }
        }

        queued_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let active_refs: Vec<&str> = active_scopes.iter().map(String::as_str).collect();
        let queued_refs: Vec<&str> = queued_entries.iter().map(|e| e.2.as_str()).collect();
        let promote_indices = select_promotable_indices(&active_refs, &queued_refs);

        let counter_key = (target_id.to_owned(), os_user.to_owned());
        let counter = self.fencing_counters.entry(counter_key).or_insert(0);

        let mut promoted = Vec::with_capacity(promote_indices.len());
        for idx in promote_indices {
            let lease_id = &queued_entries[idx].1;
            *counter = counter.saturating_add(1);
            let new_epoch = *counter;

            if let Some(stored) = self.leases.get_mut(lease_id) {
                stored.record.state = LeaseState::Active;
                stored.record.lease_epoch = new_epoch;
                stored.record.queue_position = None;
                stored.record.acquired_at_ms = Some(now_ms);
                stored.record.expires_at_ms = Some(now_ms.saturating_add(stored.record.ttl_ms));
                stored.record.grace_until_ms = None;
                stored.record.updated_at_ms = now_ms;
                promoted.push(stored.record.clone());
            }
        }

        (promoted, *counter)
    }

    fn compute_queue_position(
        &self,
        target_id: &str,
        os_user: &str,
        lease_id: &str,
    ) -> Option<u32> {
        let mut queued: Vec<(u64, &str)> = self
            .leases
            .values()
            .filter(|s| {
                s.record.key.target_id == target_id
                    && s.record.key.os_user == os_user
                    && s.record.state == LeaseState::Queued
            })
            .map(|s| (s.queue_order, s.record.lease_id.as_str()))
            .collect();
        queued.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        queued
            .iter()
            .position(|(_, id)| *id == lease_id)
            .map(|pos| u32::try_from(pos + 1).unwrap_or(u32::MAX))
    }
}

/// テスト・単体検証向けのインメモリ `LeaseStoreBackend` 実装。
#[derive(Debug, Default)]
pub struct InMemoryLeaseStore {
    state: Mutex<InMemoryState>,
}

impl InMemoryLeaseStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 指定ターゲットの `allow_subscopes` 設定を登録する（未設定時は既定 `false`）。
    pub async fn set_target_allow_subscopes(&self, target_id: impl Into<String>, allow: bool) {
        let mut state = self.state.lock().await;
        state.target_allow_subscopes.insert(target_id.into(), allow);
    }
}

#[async_trait]
impl LeaseStoreBackend for InMemoryLeaseStore {
    async fn acquire(
        &self,
        req: &LeaseAcquireRequest,
        now_ms: u64,
    ) -> Result<LeaseAcquireOutcome, LeaseError> {
        if req.lease_id.trim().is_empty()
            || req.target_id.trim().is_empty()
            || req.os_user.trim().is_empty()
            || req.owner_daemon_id.trim().is_empty()
            || req.holder_label.trim().is_empty()
            || req.ttl_ms == 0
        {
            return Err(LeaseError::InvalidParams(
                "required lease acquire fields must be non-empty and ttl_ms > 0".to_owned(),
            ));
        }

        let mut state = self.state.lock().await;
        if state.leases.contains_key(&req.lease_id) {
            return Err(LeaseError::Conflict(format!(
                "duplicate lease_id: {}",
                req.lease_id
            )));
        }

        let allow_subscopes = req.allow_subscopes.unwrap_or_else(|| {
            state
                .target_allow_subscopes
                .get(&req.target_id)
                .copied()
                .unwrap_or(false)
        });
        let normalized_scope = validate_scope(&req.scope, allow_subscopes)?;

        let has_conflict = state.leases.values().any(|s| {
            s.record.key.target_id == req.target_id
                && s.record.key.os_user == req.os_user
                && matches!(
                    s.record.state,
                    LeaseState::Active | LeaseState::GracePeriod | LeaseState::Queued
                )
                && scopes_conflict(&s.record.key.scope, &normalized_scope)
        });

        let principal_key = (req.target_id.clone(), req.os_user.clone());
        let queue_order = {
            let entry = state
                .next_queue_order
                .entry(principal_key.clone())
                .or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };

        if !has_conflict {
            let counter = state.fencing_counters.entry(principal_key).or_insert(0);
            *counter = counter.saturating_add(1);
            let new_epoch = *counter;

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
                expires_at_ms: Some(now_ms.saturating_add(req.ttl_ms)),
                grace_until_ms: None,
                ended_at_ms: None,
                end_reason: None,
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };

            state.leases.insert(
                record.lease_id.clone(),
                StoredLease {
                    record: record.clone(),
                    queue_order,
                },
            );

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
            return Err(LeaseError::ConflictBlocked(format!(
                "lease conflict on ({}, {}, {}) with fail_fast policy",
                req.target_id, req.os_user, normalized_scope
            )));
        }

        let current_epoch = *state.fencing_counters.entry(principal_key).or_insert(0);
        let mut record = LeaseRecord {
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
            queue_position: None,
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

        state.leases.insert(
            record.lease_id.clone(),
            StoredLease {
                record: record.clone(),
                queue_order,
            },
        );
        record.queue_position =
            state.compute_queue_position(&req.target_id, &req.os_user, &req.lease_id);

        Ok(LeaseAcquireOutcome {
            lease: record,
            token: None,
            conflict_attention_needed: req.conflict_policy == LeaseConflictPolicy::AskAttention,
            current_fencing_epoch: current_epoch,
        })
    }

    async fn heartbeat(
        &self,
        token: &LeaseToken,
        key: Option<&LeaseKey>,
        extend_ttl_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<LeaseRecord, LeaseError> {
        if token.lease_epoch == 0 {
            return Err(LeaseError::FencingRejected(
                "heartbeat token epoch must be greater than 0".to_owned(),
            ));
        }
        if let Some(ttl) = extend_ttl_ms
            && ttl == 0
        {
            return Err(LeaseError::InvalidParams(
                "extend_ttl_ms must be greater than 0".to_owned(),
            ));
        }

        let mut state = self.state.lock().await;
        let Some(stored) = state.leases.get_mut(&token.lease_id) else {
            return Err(LeaseError::FencingRejected(format!(
                "lease not found: {}",
                token.lease_id
            )));
        };

        if stored.record.lease_epoch != token.lease_epoch {
            return Err(LeaseError::FencingRejected(format!(
                "stale lease epoch for '{}': expected {}, got {}",
                token.lease_id, stored.record.lease_epoch, token.lease_epoch
            )));
        }
        if let Some(expected_key) = key
            && !in_memory_key_matches(&stored.record.key, expected_key)
        {
            return Err(LeaseError::FencingRejected(format!(
                "lease key mismatch for '{}'",
                token.lease_id
            )));
        }
        if !matches!(
            stored.record.state,
            LeaseState::Active | LeaseState::GracePeriod
        ) {
            return Err(LeaseError::FencingRejected(format!(
                "lease '{}' is not active or grace_period (state={:?})",
                token.lease_id, stored.record.state
            )));
        }
        if stored.record.state == LeaseState::Active
            && stored.record.expires_at_ms.is_some_and(|exp| now_ms >= exp)
        {
            return Err(LeaseError::FencingRejected(format!(
                "lease '{}' has already expired (expires_at_ms={}, now_ms={now_ms})",
                token.lease_id,
                stored.record.expires_at_ms.unwrap_or_default()
            )));
        }
        if stored.record.state == LeaseState::GracePeriod
            && stored.record.grace_until_ms.is_some_and(|g| now_ms >= g)
        {
            return Err(LeaseError::FencingRejected(format!(
                "lease '{}' grace period has already expired (grace_until_ms={}, now_ms={now_ms})",
                token.lease_id,
                stored.record.grace_until_ms.unwrap_or_default()
            )));
        }

        let effective_ttl = extend_ttl_ms.unwrap_or(stored.record.ttl_ms);
        stored.record.state = LeaseState::Active;
        stored.record.ttl_ms = effective_ttl;
        stored.record.expires_at_ms = Some(now_ms.saturating_add(effective_ttl));
        stored.record.grace_until_ms = None;
        stored.record.updated_at_ms = now_ms;
        Ok(stored.record.clone())
    }

    async fn release(
        &self,
        lease_id: &str,
        expected_epoch: Option<u64>,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseReleaseOutcome, LeaseError> {
        let mut state = self.state.lock().await;
        let (target_id, os_user, released) = {
            let Some(stored) = state.leases.get_mut(lease_id) else {
                return Err(LeaseError::NotFound(format!("lease not found: {lease_id}")));
            };
            if let Some(ep) = expected_epoch
                && stored.record.lease_epoch != ep
            {
                return Err(LeaseError::FencingRejected(format!(
                    "stale lease epoch on release for '{lease_id}'"
                )));
            }
            if !matches!(
                stored.record.state,
                LeaseState::Active | LeaseState::GracePeriod | LeaseState::Queued
            ) {
                return Err(LeaseError::Conflict(format!(
                    "lease '{lease_id}' is already ended"
                )));
            }
            stored.record.state = LeaseState::Released;
            stored.record.queue_position = None;
            stored.record.grace_until_ms = None;
            stored.record.ended_at_ms = Some(now_ms);
            stored.record.end_reason = reason
                .map(str::to_owned)
                .or_else(|| Some("released".to_owned()));
            stored.record.updated_at_ms = now_ms;
            (
                stored.record.key.target_id.clone(),
                stored.record.key.os_user.clone(),
                stored.record.clone(),
            )
        };

        let (promoted, current_fencing_epoch) =
            state.promote_principal(&target_id, &os_user, now_ms);
        Ok(LeaseReleaseOutcome {
            released,
            promoted,
            current_fencing_epoch,
        })
    }

    async fn revoke(
        &self,
        lease_id: &str,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseRevokeOutcome, LeaseError> {
        let mut state = self.state.lock().await;
        let (target_id, os_user, invalidated_epoch, revoked) = {
            let Some(stored) = state.leases.get_mut(lease_id) else {
                return Err(LeaseError::NotFound(format!("lease not found: {lease_id}")));
            };
            if !matches!(
                stored.record.state,
                LeaseState::Active | LeaseState::GracePeriod | LeaseState::Queued
            ) {
                return Err(LeaseError::Conflict(format!(
                    "lease '{lease_id}' is already ended"
                )));
            }
            let invalidated_epoch = stored.record.lease_epoch;
            stored.record.state = LeaseState::Revoked;
            stored.record.queue_position = None;
            stored.record.grace_until_ms = None;
            stored.record.ended_at_ms = Some(now_ms);
            stored.record.end_reason = reason
                .map(str::to_owned)
                .or_else(|| Some("revoked".to_owned()));
            stored.record.updated_at_ms = now_ms;
            (
                stored.record.key.target_id.clone(),
                stored.record.key.os_user.clone(),
                invalidated_epoch,
                stored.record.clone(),
            )
        };

        let counter = state
            .fencing_counters
            .entry((target_id.clone(), os_user.clone()))
            .or_insert(0);
        *counter = counter.saturating_add(1);
        let new_floor_epoch = *counter;

        let (promoted, new_fencing_epoch) = state.promote_principal(&target_id, &os_user, now_ms);

        Ok(LeaseRevokeOutcome {
            revoked,
            invalidated_epoch,
            new_floor_epoch,
            new_fencing_epoch,
            promoted,
        })
    }

    async fn mark_grace_period(
        &self,
        lease_id: &str,
        now_ms: u64,
    ) -> Result<LeaseGraceOutcome, LeaseError> {
        let mut state = self.state.lock().await;
        let (target_id, os_user, grace_period_ms, current_state) = {
            let Some(stored) = state.leases.get(lease_id) else {
                return Err(LeaseError::NotFound(format!("lease not found: {lease_id}")));
            };
            (
                stored.record.key.target_id.clone(),
                stored.record.key.os_user.clone(),
                stored.record.grace_period_ms,
                stored.record.state,
            )
        };

        let current_epoch = *state
            .fencing_counters
            .entry((target_id.clone(), os_user.clone()))
            .or_insert(0);

        if current_state == LeaseState::GracePeriod {
            let lease = state.leases[lease_id].record.clone();
            return Ok(LeaseGraceOutcome {
                lease,
                invalidated: None,
                promoted: Vec::new(),
                current_fencing_epoch: current_epoch,
            });
        }
        if current_state != LeaseState::Active {
            return Err(LeaseError::Conflict(format!(
                "lease '{lease_id}' is not active"
            )));
        }

        if grace_period_ms > 0 {
            let stored = state.leases.get_mut(lease_id).expect("lease exists");
            stored.record.state = LeaseState::GracePeriod;
            stored.record.grace_until_ms = Some(now_ms.saturating_add(grace_period_ms));
            stored.record.updated_at_ms = now_ms;
            return Ok(LeaseGraceOutcome {
                lease: stored.record.clone(),
                invalidated: None,
                promoted: Vec::new(),
                current_fencing_epoch: current_epoch,
            });
        }

        let counter = state
            .fencing_counters
            .entry((target_id.clone(), os_user.clone()))
            .or_insert(0);
        *counter = counter.saturating_add(1);
        let new_floor_epoch = *counter;

        let (invalidated_epoch, record) = {
            let stored = state.leases.get_mut(lease_id).expect("lease exists");
            let inv_epoch = stored.record.lease_epoch;
            stored.record.state = LeaseState::Expired;
            stored.record.grace_until_ms = None;
            stored.record.ended_at_ms = Some(now_ms);
            stored.record.end_reason = Some("disconnected_without_grace".to_owned());
            stored.record.updated_at_ms = now_ms;
            (inv_epoch, stored.record.clone())
        };

        let (promoted, final_epoch) = state.promote_principal(&target_id, &os_user, now_ms);
        Ok(LeaseGraceOutcome {
            invalidated: Some(LeaseInvalidation {
                target_id,
                os_user,
                lease_id: record.lease_id.clone(),
                invalidated_epoch,
                new_floor_epoch,
                record: record.clone(),
            }),
            lease: record,
            promoted,
            current_fencing_epoch: final_epoch,
        })
    }

    async fn tick(&self, now_ms: u64) -> Result<LeaseTickOutcome, LeaseError> {
        let mut state = self.state.lock().await;

        let mut candidates: Vec<(String, String, u64, String)> = state
            .leases
            .values()
            .filter(|s| {
                (s.record.state == LeaseState::Active
                    && s.record.expires_at_ms.is_some_and(|exp| exp <= now_ms))
                    || (s.record.state == LeaseState::GracePeriod
                        && s.record.grace_until_ms.is_some_and(|g| g <= now_ms))
            })
            .map(|s| {
                (
                    s.record.key.target_id.clone(),
                    s.record.key.os_user.clone(),
                    s.queue_order,
                    s.record.lease_id.clone(),
                )
            })
            .collect();
        candidates.sort();

        let mut outcome = LeaseTickOutcome::default();
        let mut affected_principals: BTreeMap<(String, String), ()> = BTreeMap::new();

        for (target_id, os_user, _, lease_id) in candidates {
            let Some(stored) = state.leases.get_mut(&lease_id) else {
                continue;
            };
            match stored.record.state {
                LeaseState::Active => {
                    let expires_at = stored.record.expires_at_ms.unwrap_or(now_ms);
                    if stored.record.grace_period_ms > 0 {
                        let grace_until = expires_at.saturating_add(stored.record.grace_period_ms);
                        if grace_until > now_ms {
                            stored.record.state = LeaseState::GracePeriod;
                            stored.record.grace_until_ms = Some(grace_until);
                            stored.record.updated_at_ms = now_ms;
                            outcome.transitioned_to_grace.push(stored.record.clone());
                            continue;
                        }
                    }

                    let invalidated_epoch = stored.record.lease_epoch;
                    stored.record.state = LeaseState::Expired;
                    stored.record.grace_until_ms = None;
                    stored.record.ended_at_ms = Some(now_ms);
                    stored.record.end_reason = if stored.record.grace_period_ms > 0 {
                        Some("grace_period_expired".to_owned())
                    } else {
                        Some("ttl_expired".to_owned())
                    };
                    stored.record.updated_at_ms = now_ms;
                    let rec = stored.record.clone();

                    let counter = state
                        .fencing_counters
                        .entry((target_id.clone(), os_user.clone()))
                        .or_insert(0);
                    *counter = counter.saturating_add(1);
                    let new_floor_epoch = *counter;

                    outcome.expired.push(LeaseInvalidation {
                        target_id: target_id.clone(),
                        os_user: os_user.clone(),
                        lease_id,
                        invalidated_epoch,
                        new_floor_epoch,
                        record: rec,
                    });
                    affected_principals.insert((target_id, os_user), ());
                }
                LeaseState::GracePeriod => {
                    let invalidated_epoch = stored.record.lease_epoch;
                    stored.record.state = LeaseState::Expired;
                    stored.record.grace_until_ms = None;
                    stored.record.ended_at_ms = Some(now_ms);
                    stored.record.end_reason = Some("grace_period_expired".to_owned());
                    stored.record.updated_at_ms = now_ms;
                    let rec = stored.record.clone();

                    let counter = state
                        .fencing_counters
                        .entry((target_id.clone(), os_user.clone()))
                        .or_insert(0);
                    *counter = counter.saturating_add(1);
                    let new_floor_epoch = *counter;

                    outcome.expired.push(LeaseInvalidation {
                        target_id: target_id.clone(),
                        os_user: os_user.clone(),
                        lease_id,
                        invalidated_epoch,
                        new_floor_epoch,
                        record: rec,
                    });
                    affected_principals.insert((target_id, os_user), ());
                }
                _ => {}
            }
        }

        for (target_id, os_user) in affected_principals.into_keys() {
            let (promoted, _) = state.promote_principal(&target_id, &os_user, now_ms);
            outcome.promoted.extend(promoted);
        }

        Ok(outcome)
    }

    async fn get_lease(&self, lease_id: &str) -> Result<Option<LeaseRecord>, LeaseError> {
        let state = self.state.lock().await;
        let Some(stored) = state.leases.get(lease_id) else {
            return Ok(None);
        };
        let mut rec = stored.record.clone();
        if rec.state == LeaseState::Queued {
            rec.queue_position =
                state.compute_queue_position(&rec.key.target_id, &rec.key.os_user, &rec.lease_id);
        }
        Ok(Some(rec))
    }

    async fn list_leases(&self, filter: &LeaseListFilter) -> Result<Vec<LeaseRecord>, LeaseError> {
        let state = self.state.lock().await;
        let mut items: Vec<&StoredLease> = state
            .leases
            .values()
            .filter(|s| {
                if let Some(t) = &filter.target_id
                    && &s.record.key.target_id != t
                {
                    return false;
                }
                if let Some(u) = &filter.os_user
                    && &s.record.key.os_user != u
                {
                    return false;
                }
                if let Some(w) = &filter.workspace_id
                    && s.record.workspace_id.as_deref() != Some(w.as_str())
                {
                    return false;
                }
                if let Some(ses) = &filter.session_id
                    && s.record.session_id.as_deref() != Some(ses.as_str())
                {
                    return false;
                }
                if let Some(st) = filter.state {
                    if s.record.state != st {
                        return false;
                    }
                } else if !filter.include_ended
                    && !matches!(
                        s.record.state,
                        LeaseState::Queued | LeaseState::Active | LeaseState::GracePeriod
                    )
                {
                    return false;
                }
                true
            })
            .collect();

        items.sort_by(|a, b| {
            a.record
                .key
                .target_id
                .cmp(&b.record.key.target_id)
                .then_with(|| a.record.key.os_user.cmp(&b.record.key.os_user))
                .then_with(|| a.queue_order.cmp(&b.queue_order))
                .then_with(|| a.record.lease_id.cmp(&b.record.lease_id))
        });

        let mut out = Vec::with_capacity(items.len());
        for s in items {
            let mut rec = s.record.clone();
            if rec.state == LeaseState::Queued {
                rec.queue_position = state.compute_queue_position(
                    &rec.key.target_id,
                    &rec.key.os_user,
                    &rec.lease_id,
                );
            } else {
                rec.queue_position = None;
            }
            out.push(rec);
        }
        Ok(out)
    }

    async fn get_queue_snapshot(
        &self,
        target_id: &str,
        os_user: &str,
    ) -> Result<LeaseQueueSnapshot, LeaseError> {
        let state = self.state.lock().await;
        let current_fencing_epoch = state
            .fencing_counters
            .get(&(target_id.to_owned(), os_user.to_owned()))
            .copied()
            .unwrap_or(0);

        let mut live: Vec<&StoredLease> = state
            .leases
            .values()
            .filter(|s| {
                s.record.key.target_id == target_id
                    && s.record.key.os_user == os_user
                    && matches!(
                        s.record.state,
                        LeaseState::Active | LeaseState::GracePeriod | LeaseState::Queued
                    )
            })
            .collect();
        live.sort_by(|a, b| {
            a.queue_order
                .cmp(&b.queue_order)
                .then_with(|| a.record.lease_id.cmp(&b.record.lease_id))
        });

        let mut active_leases = Vec::new();
        let mut queued_leases = Vec::new();
        let mut q_pos = 0u32;

        for s in live {
            let mut rec = s.record.clone();
            if rec.state == LeaseState::Queued {
                q_pos = q_pos.saturating_add(1);
                rec.queue_position = Some(q_pos);
                queued_leases.push(rec);
            } else {
                rec.queue_position = None;
                active_leases.push(rec);
            }
        }

        Ok(LeaseQueueSnapshot {
            target_id: target_id.to_owned(),
            os_user: os_user.to_owned(),
            current_fencing_epoch,
            active_leases,
            queued_leases,
        })
    }

    async fn verify_fence(&self, key: &LeaseKey, token: &LeaseToken) -> Result<(), LeaseError> {
        if token.lease_epoch == 0 {
            return Err(LeaseError::FencingRejected(
                "lease_epoch must be greater than 0".to_owned(),
            ));
        }
        let state = self.state.lock().await;
        let Some(stored) = state.leases.get(&token.lease_id) else {
            return Err(LeaseError::FencingRejected(format!(
                "lease not found: {}",
                token.lease_id
            )));
        };
        if stored.record.state != LeaseState::Active {
            return Err(LeaseError::FencingRejected(format!(
                "lease '{}' is not active (state={:?})",
                token.lease_id, stored.record.state
            )));
        }
        if stored.record.lease_epoch != token.lease_epoch {
            return Err(LeaseError::FencingRejected(format!(
                "lease '{}' epoch mismatch: expected {}, got {}",
                token.lease_id, stored.record.lease_epoch, token.lease_epoch
            )));
        }
        if !in_memory_key_matches(&stored.record.key, key) {
            return Err(LeaseError::FencingRejected(format!(
                "lease '{}' key mismatch",
                token.lease_id
            )));
        }
        Ok(())
    }

    async fn recover_owner_leases_on_startup(
        &self,
        owner_daemon_id: &str,
        now_ms: u64,
    ) -> Result<LeaseRecoveryOutcome, LeaseError> {
        let mut state = self.state.lock().await;

        let mut targets: Vec<(String, String, u64, String)> = state
            .leases
            .values()
            .filter(|s| {
                s.record.owner_daemon_id == owner_daemon_id
                    && matches!(s.record.state, LeaseState::Active | LeaseState::GracePeriod)
            })
            .map(|s| {
                (
                    s.record.key.target_id.clone(),
                    s.record.key.os_user.clone(),
                    s.queue_order,
                    s.record.lease_id.clone(),
                )
            })
            .collect();
        targets.sort();

        let mut outcome = LeaseRecoveryOutcome::default();
        let mut principals: BTreeMap<(String, String), ()> = BTreeMap::new();

        for (target_id, os_user, _, lease_id) in targets {
            let counter = state
                .fencing_counters
                .entry((target_id.clone(), os_user.clone()))
                .or_insert(0);
            *counter = counter.saturating_add(1);
            let new_floor_epoch = *counter;

            if let Some(stored) = state.leases.get_mut(&lease_id) {
                let invalidated_epoch = stored.record.lease_epoch;
                stored.record.state = LeaseState::Expired;
                stored.record.grace_until_ms = None;
                stored.record.ended_at_ms = Some(now_ms);
                stored.record.end_reason = Some("daemon_startup_recovery".to_owned());
                stored.record.updated_at_ms = now_ms;
                outcome.expired.push(LeaseInvalidation {
                    target_id: target_id.clone(),
                    os_user: os_user.clone(),
                    lease_id,
                    invalidated_epoch,
                    new_floor_epoch,
                    record: stored.record.clone(),
                });
                principals.insert((target_id, os_user), ());
            }
        }

        for (target_id, os_user) in principals.into_keys() {
            let (promoted, _) = state.promote_principal(&target_id, &os_user, now_ms);
            outcome.promoted.extend(promoted);
        }

        Ok(outcome)
    }

    async fn set_conflict_attention_id(
        &self,
        lease_id: &str,
        attention_id: &str,
        now_ms: u64,
    ) -> Result<bool, LeaseError> {
        let mut state = self.state.lock().await;
        if let Some(stored) = state.leases.get_mut(lease_id) {
            stored.record.conflict_attention_id = Some(attention_id.to_owned());
            stored.record.updated_at_ms = now_ms;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

fn in_memory_key_matches(stored: &LeaseKey, candidate: &LeaseKey) -> bool {
    if stored.target_id != candidate.target_id || stored.os_user != candidate.os_user {
        return false;
    }
    if stored.scope == candidate.scope {
        return true;
    }
    match validate_scope(&candidate.scope, true) {
        Ok(normalized) => stored.scope == normalized,
        Err(_) => false,
    }
}
