//! 排他貸出エンジン本体（`LeaseEngine` + `LeaseFenceVerifier` 実装 + 同期 `LeaseFenceObserver` 発火）。

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nexum_contracts::{LeaseKey, LeaseQueueSnapshot, LeaseRecord, LeaseToken};
use nexum_core::driver::{BoxFuture, DriverError};
use nexum_core::lease::{LeaseFenceObserver, LeaseFenceVerifier};
use nexum_storage::{
    LeaseAcquireOutcome, LeaseAcquireRequest, LeaseGraceOutcome, LeaseInvalidation,
    LeaseListFilter, LeaseRecoveryOutcome, LeaseReleaseOutcome, LeaseRevokeOutcome,
    LeaseTickOutcome, PostgresSharedStorage, SqliteStorage,
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::LeaseError;
use crate::store::{InMemoryLeaseStore, LeaseStoreBackend, PostgresLeaseStore, SqliteLeaseStore};

/// 排他貸出・フェンシング検証・失効オブザーバ通知を統合するエンジン。
#[derive(Clone)]
pub struct LeaseEngine {
    backend: Arc<dyn LeaseStoreBackend>,
    owner_daemon_id: String,
    observers: Arc<RwLock<Vec<Arc<dyn LeaseFenceObserver>>>>,
}

impl std::fmt::Debug for LeaseEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseEngine")
            .field("owner_daemon_id", &self.owner_daemon_id)
            .finish()
    }
}

impl LeaseEngine {
    /// 任意の `LeaseStoreBackend` からエンジンを構築する。
    pub fn new(backend: Arc<dyn LeaseStoreBackend>, owner_daemon_id: impl Into<String>) -> Self {
        Self {
            backend,
            owner_daemon_id: owner_daemon_id.into(),
            observers: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// SQLite バックエンドでエンジンを構築する。
    pub fn with_sqlite(storage: SqliteStorage, owner_daemon_id: impl Into<String>) -> Self {
        Self::new(Arc::new(SqliteLeaseStore::new(storage)), owner_daemon_id)
    }

    /// PostgreSQL 共有台帳バックエンドでエンジンを構築する。
    pub fn with_postgres(
        storage: PostgresSharedStorage,
        owner_daemon_id: impl Into<String>,
    ) -> Self {
        Self::new(Arc::new(PostgresLeaseStore::new(storage)), owner_daemon_id)
    }

    /// インメモリバックエンドでエンジンを構築する（テスト用）。
    pub fn in_memory(owner_daemon_id: impl Into<String>) -> (Self, Arc<InMemoryLeaseStore>) {
        let store = Arc::new(InMemoryLeaseStore::new());
        let engine = Self::new(
            Arc::clone(&store) as Arc<dyn LeaseStoreBackend>,
            owner_daemon_id,
        );
        (engine, store)
    }

    /// 自デーモンの `owner_daemon_id` を返す。
    pub fn owner_daemon_id(&self) -> &str {
        &self.owner_daemon_id
    }

    /// フェンシング失効通知を受け取る `LeaseFenceObserver` を登録する。
    pub async fn register_observer(&self, observer: Arc<dyn LeaseFenceObserver>) {
        let mut guard = self.observers.write().await;
        guard.push(observer);
    }

    /// 排他リースを取得（または競合ポリシーに従いキュー登録／拒否）する。
    pub async fn acquire(
        &self,
        mut req: LeaseAcquireRequest,
        now_ms: u64,
    ) -> Result<LeaseAcquireOutcome, LeaseError> {
        if req.owner_daemon_id.trim().is_empty() {
            req.owner_daemon_id = self.owner_daemon_id.clone();
        }
        if req.lease_id.trim().is_empty() {
            req.lease_id = format!("lse_{}", uuid::Uuid::new_v4().simple());
        }
        self.backend.acquire(&req, now_ms).await
    }

    /// ハートビートで `Active` 維持／`GracePeriod` 復帰および TTL 延長を行う。
    pub async fn heartbeat(
        &self,
        token: &LeaseToken,
        key: Option<&LeaseKey>,
        extend_ttl_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<LeaseRecord, LeaseError> {
        self.backend
            .heartbeat(token, key, extend_ttl_ms, now_ms)
            .await
    }

    /// リースを正常解放し、飢餓防止 FIFO 規則に従って待機リースを昇格する。
    ///
    /// 稼働中だったリース（`released.lease_epoch > 0`）を解放した場合は、
    /// 登録済みの全 `LeaseFenceObserver::on_fence_invalidated` を同期発火して
    /// 既存 SSH チャネル・SFTP・ポートフォワード・トンネル子プロセスを即時切断する。
    pub async fn release(
        &self,
        lease_id: &str,
        expected_epoch: Option<u64>,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseReleaseOutcome, LeaseError> {
        let outcome = self
            .backend
            .release(lease_id, expected_epoch, reason, now_ms)
            .await?;

        if outcome.released.lease_epoch > 0 {
            self.notify_observers(
                &outcome.released.key.target_id,
                &outcome.released.key.os_user,
                &outcome.released.lease_id,
                outcome.released.lease_epoch,
                outcome.released.lease_epoch,
            )
            .await;
        }

        Ok(outcome)
    }

    /// リースを強制回収（`Revoked`）する。
    ///
    /// 待機者 0 件でも `last_epoch += 1` を行い、トランザクション確定直後かつ戻り値返却前に
    /// 登録済みの全 `LeaseFenceObserver::on_fence_invalidated` を同期発火する。
    pub async fn revoke(
        &self,
        lease_id: &str,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<LeaseRevokeOutcome, LeaseError> {
        let outcome = self.backend.revoke(lease_id, reason, now_ms).await?;

        self.notify_observers(
            &outcome.revoked.key.target_id,
            &outcome.revoked.key.os_user,
            &outcome.revoked.lease_id,
            outcome.invalidated_epoch,
            outcome.new_floor_epoch,
        )
        .await;

        Ok(outcome)
    }

    /// 切断検知時に `GracePeriod` へ遷移させる（`grace_period_ms == 0` なら即 `Expired` + Observer 発火）。
    pub async fn mark_grace_period(
        &self,
        lease_id: &str,
        now_ms: u64,
    ) -> Result<LeaseGraceOutcome, LeaseError> {
        let outcome = self.backend.mark_grace_period(lease_id, now_ms).await?;
        if let Some(inv) = &outcome.invalidated {
            self.notify_invalidation(inv).await;
        }
        Ok(outcome)
    }

    /// 決定論的 Reaper。期限切れの `Active` / `GracePeriod` を処理し、失効した全リースについて Observer を発火する。
    pub async fn tick(&self, now_ms: u64) -> Result<LeaseTickOutcome, LeaseError> {
        let outcome = self.backend.tick(now_ms).await?;
        for inv in &outcome.expired {
            self.notify_invalidation(inv).await;
        }
        Ok(outcome)
    }

    /// 起動時に自 `owner_daemon_id` の残存リースを回収し、Observer を発火する。
    pub async fn recover_on_startup(
        &self,
        now_ms: u64,
    ) -> Result<LeaseRecoveryOutcome, LeaseError> {
        let outcome = self
            .backend
            .recover_owner_leases_on_startup(&self.owner_daemon_id, now_ms)
            .await?;
        for inv in &outcome.expired {
            self.notify_invalidation(inv).await;
        }
        Ok(outcome)
    }

    /// `lease_id` でリースを取得する。
    pub async fn get_lease(&self, lease_id: &str) -> Result<Option<LeaseRecord>, LeaseError> {
        self.backend.get_lease(lease_id).await
    }

    /// 条件付きでリース一覧を取得する。
    pub async fn list_leases(
        &self,
        filter: &LeaseListFilter,
    ) -> Result<Vec<LeaseRecord>, LeaseError> {
        self.backend.list_leases(filter).await
    }

    /// `(target_id, os_user)` の待機列スナップショットを取得する。
    pub async fn get_queue_snapshot(
        &self,
        target_id: &str,
        os_user: &str,
    ) -> Result<LeaseQueueSnapshot, LeaseError> {
        self.backend.get_queue_snapshot(target_id, os_user).await
    }

    /// `AskAttention` 起票後の `conflict_attention_id` を紐づける。
    pub async fn set_conflict_attention_id(
        &self,
        lease_id: &str,
        attention_id: &str,
        now_ms: u64,
    ) -> Result<bool, LeaseError> {
        self.backend
            .set_conflict_attention_id(lease_id, attention_id, now_ms)
            .await
    }

    /// バックグラウンド Reaper タスクを起動する（`cancel` でグレースフル停止）。
    pub fn spawn_reaper(
        self: &Arc<Self>,
        interval: Duration,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let now_ms = current_unix_ms();
                        if let Err(err) = engine.tick(now_ms).await {
                            tracing::warn!(error = %err, "lease reaper tick failed");
                        }
                    }
                }
            }
        })
    }

    async fn notify_invalidation(&self, inv: &LeaseInvalidation) {
        self.notify_observers(
            &inv.target_id,
            &inv.os_user,
            &inv.lease_id,
            inv.invalidated_epoch,
            inv.new_floor_epoch,
        )
        .await;
    }

    async fn notify_observers(
        &self,
        target_id: &str,
        os_user: &str,
        lease_id: &str,
        invalidated_epoch: u64,
        new_floor_epoch: u64,
    ) {
        let observers: Vec<Arc<dyn LeaseFenceObserver>> = {
            let guard = self.observers.read().await;
            guard.clone()
        };
        for observer in observers {
            observer
                .on_fence_invalidated(
                    target_id,
                    os_user,
                    lease_id,
                    invalidated_epoch,
                    new_floor_epoch,
                )
                .await;
        }
    }
}

impl LeaseFenceVerifier for LeaseEngine {
    fn verify_fence<'a>(
        &'a self,
        key: &'a LeaseKey,
        token: &'a LeaseToken,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            self.backend
                .verify_fence(key, token)
                .await
                .map_err(LeaseError::into_driver_error)
        })
    }
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use nexum_contracts::LeaseConflictPolicy;

    use super::*;

    type RecordedInvalidation = (String, String, String, u64, u64);

    struct RecordingObserver {
        events: Mutex<Vec<RecordedInvalidation>>,
    }

    impl RecordingObserver {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
            }
        }
    }

    impl LeaseFenceObserver for RecordingObserver {
        fn on_fence_invalidated<'a>(
            &'a self,
            target_id: &'a str,
            os_user: &'a str,
            lease_id: &'a str,
            invalidated_epoch: u64,
            new_floor_epoch: u64,
        ) -> BoxFuture<'a, ()> {
            self.events.lock().unwrap().push((
                target_id.to_owned(),
                os_user.to_owned(),
                lease_id.to_owned(),
                invalidated_epoch,
                new_floor_epoch,
            ));
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn releaseは稼働中リース解放時にobserverを即時発火しqueued解放時は発火しない() {
        let (engine, _store) = LeaseEngine::in_memory("dmn_obs");
        let obs = Arc::new(RecordingObserver::new());
        engine
            .register_observer(Arc::clone(&obs) as Arc<dyn LeaseFenceObserver>)
            .await;

        let active = engine
            .acquire(
                LeaseAcquireRequest {
                    lease_id: "lse_active".to_owned(),
                    target_id: "tgt_1".to_owned(),
                    os_user: "deploy".to_owned(),
                    scope: "*".to_owned(),
                    owner_daemon_id: "dmn_obs".to_owned(),
                    workspace_id: None,
                    session_id: None,
                    holder_label: "h1".to_owned(),
                    conflict_policy: LeaseConflictPolicy::AutoQueue,
                    conflict_attention_id: None,
                    ttl_ms: 60_000,
                    grace_period_ms: 5_000,
                    allow_subscopes: Some(false),
                },
                1_000,
            )
            .await
            .expect("acquire active");
        let epoch = active.lease.lease_epoch;
        assert!(epoch > 0);

        let queued = engine
            .acquire(
                LeaseAcquireRequest {
                    lease_id: "lse_queued".to_owned(),
                    target_id: "tgt_1".to_owned(),
                    os_user: "deploy".to_owned(),
                    scope: "*".to_owned(),
                    owner_daemon_id: "dmn_obs".to_owned(),
                    workspace_id: None,
                    session_id: None,
                    holder_label: "h2".to_owned(),
                    conflict_policy: LeaseConflictPolicy::AutoQueue,
                    conflict_attention_id: None,
                    ttl_ms: 60_000,
                    grace_period_ms: 5_000,
                    allow_subscopes: Some(false),
                },
                1_100,
            )
            .await
            .expect("acquire queued");
        assert_eq!(queued.lease.lease_epoch, 0);

        // Queued リース解放では Observer は発火しない
        engine
            .release("lse_queued", None, Some("cancel"), 1_200)
            .await
            .expect("release queued");
        assert!(obs.events.lock().unwrap().is_empty());

        // Active リース解放では Observer が即座に発火する
        engine
            .release("lse_active", Some(epoch), Some("done"), 1_300)
            .await
            .expect("release active");
        let recorded = obs.events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0],
            (
                "tgt_1".to_owned(),
                "deploy".to_owned(),
                "lse_active".to_owned(),
                epoch,
                epoch
            )
        );
    }
}
