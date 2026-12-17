//! `nexum-lease` 決定論的テストスイート。
//!
//! スコープ規則・並行競合・飢餓防止 FIFO・`GracePeriod`・`revoke` 強制回収 & 同期 Observer 発火・
//! `LeaseFenceVerifier`・`SecretMasker`・SQLite バックエンド連携を網羅的に検証する。

use std::collections::BTreeMap;
use std::sync::Arc;

use nexum_contracts::{
    ErrorCode, HostKeyPolicy, LeaseConflictPolicy, LeaseKey, LeaseState, LeaseToken,
    RemoteAuthConfig, RemoteTargetRecord, RemoteTransportKind, WorkspaceRecord,
};
use nexum_core::driver::{BoxFuture, DriverError};
use nexum_core::lease::{LeaseFenceObserver, LeaseFenceVerifier};
use nexum_lease::{
    LeaseAcquireRequest, LeaseEngine, LeaseListFilter, SecretMasker, mask_audit_summary,
    scopes_conflict, validate_scope,
};
use nexum_storage::SqliteStorage;
use tokio::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedInvalidation {
    target_id: String,
    os_user: String,
    lease_id: String,
    invalidated_epoch: u64,
    new_floor_epoch: u64,
}

#[derive(Default)]
struct RecordingObserver {
    events: Mutex<Vec<ObservedInvalidation>>,
}

impl RecordingObserver {
    async fn snapshot(&self) -> Vec<ObservedInvalidation> {
        self.events.lock().await.clone()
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
        Box::pin(async move {
            self.events.lock().await.push(ObservedInvalidation {
                target_id: target_id.to_owned(),
                os_user: os_user.to_owned(),
                lease_id: lease_id.to_owned(),
                invalidated_epoch,
                new_floor_epoch,
            });
        })
    }
}

fn sample_req(
    lease_id: &str,
    target_id: &str,
    os_user: &str,
    scope: &str,
    policy: LeaseConflictPolicy,
    ttl_ms: u64,
    grace_period_ms: u64,
) -> LeaseAcquireRequest {
    LeaseAcquireRequest {
        lease_id: lease_id.to_owned(),
        target_id: target_id.to_owned(),
        os_user: os_user.to_owned(),
        scope: scope.to_owned(),
        owner_daemon_id: "daemon-test-1".to_owned(),
        workspace_id: None,
        session_id: None,
        holder_label: format!("holder-{lease_id}"),
        conflict_policy: policy,
        conflict_attention_id: None,
        ttl_ms,
        grace_period_ms,
        allow_subscopes: None,
    }
}

fn sample_target(target_id: &str, allow_subscopes: bool) -> RemoteTargetRecord {
    RemoteTargetRecord {
        target_id: target_id.to_owned(),
        workspace_id: None,
        name: format!("Target {target_id}"),
        transport: RemoteTransportKind::DirectSsh,
        host: "198.51.100.10".to_owned(),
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

#[test]
fn scope_validation_and_conflict_matrix() {
    // allow_subscopes = false 時は "*" のみ許可
    assert_eq!(validate_scope("*", false).expect("star allowed"), "*");
    let err = validate_scope("workdir:/srv/app", false).expect_err("subscope rejected");
    assert_eq!(err.error_code(), ErrorCode::InvalidParams);
    let err = validate_scope("resource:gpu:0", false).expect_err("resource rejected");
    assert_eq!(err.error_code(), ErrorCode::InvalidParams);

    // workdir POSIX 正規化と不正入力拒否
    assert_eq!(
        validate_scope("workdir:/srv//app/", true).expect("normalized"),
        "workdir:/srv/app"
    );
    assert_eq!(
        validate_scope("workdir:/", true).expect("root"),
        "workdir:/"
    );
    assert!(validate_scope("workdir:relative/path", true).is_err());
    assert!(validate_scope("workdir:/srv/../etc", true).is_err());
    assert!(validate_scope("workdir:/srv/./app", true).is_err());
    assert!(validate_scope("workdir:/srv\\app", true).is_err());
    assert!(validate_scope("workdir:/srv/app\0", true).is_err());
    assert!(validate_scope("workdir:", true).is_err());

    // resource 書式検証
    assert_eq!(
        validate_scope("resource:gpu:0", true).expect("gpu0"),
        "resource:gpu:0"
    );
    assert_eq!(
        validate_scope("resource:gpu:*", true).expect("gpu*"),
        "resource:gpu:*"
    );
    assert_eq!(
        validate_scope("resource:port_tcp:127.0.0.1:5432", true).expect("port"),
        "resource:port_tcp:127.0.0.1:5432"
    );
    assert!(validate_scope("resource:GPU:0", true).is_err());
    assert!(validate_scope("resource::0", true).is_err());
    assert!(validate_scope("resource:gpu:", true).is_err());
    assert!(validate_scope("unknown:foo", true).is_err());

    // 衝突マトリクス
    assert!(scopes_conflict("*", "workdir:/srv/app"));
    assert!(scopes_conflict("workdir:/srv/app", "*"));
    assert!(scopes_conflict("workdir:/srv/app", "workdir:/srv/app"));
    assert!(scopes_conflict("workdir:/srv/app", "workdir:/srv/app/sub"));
    assert!(scopes_conflict("workdir:/srv/app/sub", "workdir:/srv/app"));
    // セグメント境界判定: /srv/app と /srv/app2 は非衝突！
    assert!(!scopes_conflict("workdir:/srv/app", "workdir:/srv/app2"));
    assert!(!scopes_conflict("workdir:/srv/foo", "workdir:/srv/foobar"));
    // resource 衝突判定
    assert!(scopes_conflict("resource:gpu:0", "resource:gpu:0"));
    assert!(scopes_conflict("resource:gpu:*", "resource:gpu:0"));
    assert!(scopes_conflict("resource:gpu:1", "resource:gpu:*"));
    assert!(!scopes_conflict("resource:gpu:0", "resource:gpu:1"));
    assert!(!scopes_conflict("resource:gpu:0", "resource:port:0"));
    // 異種プレフィックスは非衝突
    assert!(!scopes_conflict("workdir:/srv/app", "resource:gpu:0"));
}

#[tokio::test]
async fn concurrent_acquire_grants_exactly_one_active_and_queues_rest_fifo() {
    let storage = SqliteStorage::open_in_memory().await.expect("open memory");
    storage
        .create_remote_target(&sample_target("srv-1", false))
        .await
        .expect("create target");

    let engine = Arc::new(LeaseEngine::with_sqlite(storage, "daemon-a"));

    let (r1, r2, r3, r4) = tokio::join!(
        engine.acquire(
            sample_req(
                "lse-1",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                30_000,
                5_000
            ),
            1_000
        ),
        engine.acquire(
            sample_req(
                "lse-2",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                30_000,
                5_000
            ),
            1_001
        ),
        engine.acquire(
            sample_req(
                "lse-3",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                30_000,
                5_000
            ),
            1_002
        ),
        engine.acquire(
            sample_req(
                "lse-4",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                30_000,
                5_000
            ),
            1_003
        ),
    );

    let results = [
        r1.expect("r1"),
        r2.expect("r2"),
        r3.expect("r3"),
        r4.expect("r4"),
    ];

    let active_count = results
        .iter()
        .filter(|r| r.lease.state == LeaseState::Active)
        .count();
    let queued_count = results
        .iter()
        .filter(|r| r.lease.state == LeaseState::Queued)
        .count();

    assert_eq!(active_count, 1);
    assert_eq!(queued_count, 3);

    let snap = engine
        .get_queue_snapshot("srv-1", "deploy")
        .await
        .expect("snapshot");
    assert_eq!(snap.active_leases.len(), 1);
    assert_eq!(snap.queued_leases.len(), 3);
    assert_eq!(snap.current_fencing_epoch, 1);
    assert_eq!(snap.queued_leases[0].queue_position, Some(1));
    assert_eq!(snap.queued_leases[1].queue_position, Some(2));
    assert_eq!(snap.queued_leases[2].queue_position, Some(3));
}

#[tokio::test]
async fn starvation_free_fifo_prevents_subscope_overtaking_star_waiter() {
    let (engine, store) = LeaseEngine::in_memory("daemon-1");
    store.set_target_allow_subscopes("srv-gpu", true).await;

    // 1. workdir:/a が Active 取得
    let a = engine
        .acquire(
            sample_req(
                "lse-a",
                "srv-gpu",
                "deploy",
                "workdir:/a",
                LeaseConflictPolicy::AutoQueue,
                60_000,
                0,
            ),
            1_000,
        )
        .await
        .expect("acquire a");
    assert_eq!(a.lease.state, LeaseState::Active);
    assert_eq!(a.lease.lease_epoch, 1);

    // 2. "*" が衝突して FIFO 先頭 Queued へ入る
    let star = engine
        .acquire(
            sample_req(
                "lse-star",
                "srv-gpu",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                60_000,
                0,
            ),
            1_100,
        )
        .await
        .expect("acquire star");
    assert_eq!(star.lease.state, LeaseState::Queued);
    assert_eq!(star.lease.queue_position, Some(1));

    // 3. workdir:/b は workdir:/a とは非衝突だが、先頭待機中の "*" と衝突するため追い越し不可！
    let b = engine
        .acquire(
            sample_req(
                "lse-b",
                "srv-gpu",
                "deploy",
                "workdir:/b",
                LeaseConflictPolicy::AutoQueue,
                60_000,
                0,
            ),
            1_200,
        )
        .await
        .expect("acquire b");
    assert_eq!(b.lease.state, LeaseState::Queued);
    assert_eq!(b.lease.queue_position, Some(2));

    // 4. workdir:/a を解放 → "*" のみが昇格し、workdir:/b はまだ Queued(#1) のまま
    let rel_a = engine
        .release("lse-a", Some(1), Some("done"), 2_000)
        .await
        .expect("release a");
    assert_eq!(rel_a.promoted.len(), 1);
    assert_eq!(rel_a.promoted[0].lease_id, "lse-star");
    assert_eq!(rel_a.promoted[0].lease_epoch, 2);

    let b_after_a = engine
        .get_lease("lse-b")
        .await
        .expect("get b")
        .expect("b exists");
    assert_eq!(b_after_a.state, LeaseState::Queued);
    assert_eq!(b_after_a.queue_position, Some(1));

    // 5. "*" を解放 → ようやく workdir:/b が Active へ昇格
    let rel_star = engine
        .release("lse-star", Some(2), Some("done"), 3_000)
        .await
        .expect("release star");
    assert_eq!(rel_star.promoted.len(), 1);
    assert_eq!(rel_star.promoted[0].lease_id, "lse-b");
    assert_eq!(rel_star.promoted[0].lease_epoch, 3);
}

#[tokio::test]
async fn fail_fast_and_ask_attention_policies() {
    let (engine, _store) = LeaseEngine::in_memory("daemon-1");

    let first = engine
        .acquire(
            sample_req(
                "lse-1",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                60_000,
                5_000,
            ),
            1_000,
        )
        .await
        .expect("first");
    assert_eq!(first.lease.state, LeaseState::Active);

    // FailFast は LeaseConflictBlocked
    let err = engine
        .acquire(
            sample_req(
                "lse-ff",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::FailFast,
                60_000,
                5_000,
            ),
            1_100,
        )
        .await
        .expect_err("fail fast");
    assert_eq!(err.error_code(), ErrorCode::LeaseConflictBlocked);

    // AskAttention は Queued + conflict_attention_needed = true
    let ask = engine
        .acquire(
            sample_req(
                "lse-ask",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::AskAttention,
                60_000,
                5_000,
            ),
            1_200,
        )
        .await
        .expect("ask attention");
    assert_eq!(ask.lease.state, LeaseState::Queued);
    assert!(ask.conflict_attention_needed);
    assert_eq!(ask.lease.queue_position, Some(1));
}

#[tokio::test]
async fn grace_period_holds_exclusivity_recovers_on_heartbeat_and_expires_on_tick() {
    let (engine, _store) = LeaseEngine::in_memory("daemon-1");
    let observer = Arc::new(RecordingObserver::default());
    engine
        .register_observer(Arc::clone(&observer) as Arc<dyn LeaseFenceObserver>)
        .await;

    let l1 = engine
        .acquire(
            sample_req(
                "lse-1",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                10_000,
                5_000,
            ),
            1_000,
        )
        .await
        .expect("l1");
    let token1 = l1.token.clone().expect("token1");

    // 待機者登録
    let l2 = engine
        .acquire(
            sample_req(
                "lse-2",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                10_000,
                5_000,
            ),
            1_100,
        )
        .await
        .expect("l2");
    assert_eq!(l2.lease.state, LeaseState::Queued);

    // 切断 → GracePeriod (grace_until = 7_000)。待機者にはまだ渡さない。
    let gp = engine
        .mark_grace_period("lse-1", 2_000)
        .await
        .expect("mark grace");
    assert_eq!(gp.lease.state, LeaseState::GracePeriod);
    assert_eq!(gp.lease.grace_until_ms, Some(7_000));
    assert!(gp.promoted.is_empty());
    assert!(observer.snapshot().await.is_empty());

    // GracePeriod 中は別クライアントの FailFast も依然ブロックされる
    let blocked = engine
        .acquire(
            sample_req(
                "lse-3",
                "srv-1",
                "deploy",
                "*",
                LeaseConflictPolicy::FailFast,
                10_000,
                0,
            ),
            3_000,
        )
        .await
        .expect_err("still blocked during grace");
    assert_eq!(blocked.error_code(), ErrorCode::LeaseConflictBlocked);

    // 猶予内の再接続 heartbeat で Active へ復帰＋TTL 延長
    let key = LeaseKey {
        target_id: "srv-1".to_owned(),
        os_user: "deploy".to_owned(),
        scope: "*".to_owned(),
    };
    let hb = engine
        .heartbeat(&token1, Some(&key), Some(10_000), 4_000)
        .await
        .expect("heartbeat recovery");
    assert_eq!(hb.state, LeaseState::Active);
    assert_eq!(hb.expires_at_ms, Some(14_000));
    assert_eq!(hb.grace_until_ms, None);

    // TTL 満了時点 (14_000) の tick → GracePeriod (grace_until = 19_000) へ遷移
    let t1 = engine.tick(14_000).await.expect("tick 1");
    assert_eq!(t1.transitioned_to_grace.len(), 1);
    assert!(t1.expired.is_empty());
    assert!(t1.promoted.is_empty());

    // GracePeriod 満了時点 (19_000) の tick → Expired + last_epoch 増加 + Observer 発火 + lse-2 昇格
    let t2 = engine.tick(19_000).await.expect("tick 2");
    assert_eq!(t2.expired.len(), 1);
    assert_eq!(t2.expired[0].lease_id, "lse-1");
    assert_eq!(t2.expired[0].invalidated_epoch, 1);
    assert_eq!(t2.expired[0].new_floor_epoch, 2);
    assert_eq!(t2.promoted.len(), 1);
    assert_eq!(t2.promoted[0].lease_id, "lse-2");
    assert_eq!(t2.promoted[0].lease_epoch, 3);

    let obs_events = observer.snapshot().await;
    assert_eq!(obs_events.len(), 1);
    assert_eq!(obs_events[0].lease_id, "lse-1");
    assert_eq!(obs_events[0].invalidated_epoch, 1);
    assert_eq!(obs_events[0].new_floor_epoch, 2);

    // 旧トークンでの heartbeat / verify_fence は LeaseFencingRejected
    let err = engine
        .heartbeat(&token1, Some(&key), None, 19_100)
        .await
        .expect_err("stale heartbeat");
    assert_eq!(err.error_code(), ErrorCode::LeaseFencingRejected);

    let fence_err = engine
        .verify_fence(&key, &token1)
        .await
        .expect_err("stale fence");
    assert!(matches!(
        fence_err,
        DriverError::Coded {
            code: ErrorCode::LeaseFencingRejected,
            ..
        }
    ));
}

#[tokio::test]
async fn revoke_increments_epoch_and_fires_observer_with_and_without_waiters() {
    let storage = SqliteStorage::open_in_memory().await.expect("open memory");
    storage
        .create_remote_target(&sample_target("srv-rev", false))
        .await
        .expect("create target");

    let engine = LeaseEngine::with_sqlite(storage, "daemon-rev");
    let observer = Arc::new(RecordingObserver::default());
    engine
        .register_observer(Arc::clone(&observer) as Arc<dyn LeaseFenceObserver>)
        .await;

    let key = LeaseKey {
        target_id: "srv-rev".to_owned(),
        os_user: "deploy".to_owned(),
        scope: "*".to_owned(),
    };

    // --- ケース 1: 待機者 0 件での強制回収 ---
    let solo = engine
        .acquire(
            sample_req(
                "lse-solo",
                "srv-rev",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                60_000,
                5_000,
            ),
            1_000,
        )
        .await
        .expect("solo");
    let solo_token = solo.token.clone().expect("solo token");
    assert_eq!(solo_token.lease_epoch, 1);
    engine
        .verify_fence(&key, &solo_token)
        .await
        .expect("solo fence valid");

    let rev1 = engine
        .revoke("lse-solo", Some("operator force revoke"), 1_500)
        .await
        .expect("revoke solo");
    assert_eq!(rev1.revoked.state, LeaseState::Revoked);
    assert_eq!(rev1.invalidated_epoch, 1);
    assert_eq!(rev1.new_floor_epoch, 2);
    assert_eq!(rev1.new_fencing_epoch, 2);
    assert!(rev1.promoted.is_empty());

    // revoke 返却時点で Observer が同期発火済みであること
    let events = observer.snapshot().await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0],
        ObservedInvalidation {
            target_id: "srv-rev".to_owned(),
            os_user: "deploy".to_owned(),
            lease_id: "lse-solo".to_owned(),
            invalidated_epoch: 1,
            new_floor_epoch: 2,
        }
    );

    // 旧トークンは確実に LeaseFencingRejected
    let err = engine
        .verify_fence(&key, &solo_token)
        .await
        .expect_err("revoked fence");
    assert!(matches!(
        err,
        DriverError::Coded {
            code: ErrorCode::LeaseFencingRejected,
            ..
        }
    ));

    // --- ケース 2: 待機者ありでの強制回収 ---
    let a = engine
        .acquire(
            sample_req(
                "lse-a",
                "srv-rev",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                60_000,
                5_000,
            ),
            2_000,
        )
        .await
        .expect("acquire a");
    let token_a = a.token.clone().expect("token a");
    assert_eq!(token_a.lease_epoch, 3);

    let b = engine
        .acquire(
            sample_req(
                "lse-b",
                "srv-rev",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                60_000,
                5_000,
            ),
            2_100,
        )
        .await
        .expect("acquire b");
    assert_eq!(b.lease.state, LeaseState::Queued);

    let rev2 = engine
        .revoke("lse-a", Some("handover"), 2_500)
        .await
        .expect("revoke a");
    assert_eq!(rev2.invalidated_epoch, 3);
    assert_eq!(rev2.new_floor_epoch, 4);
    assert_eq!(rev2.new_fencing_epoch, 5);
    assert_eq!(rev2.promoted.len(), 1);
    assert_eq!(rev2.promoted[0].lease_id, "lse-b");
    assert_eq!(rev2.promoted[0].lease_epoch, 5);

    let events2 = observer.snapshot().await;
    assert_eq!(events2.len(), 2);
    assert_eq!(events2[1].lease_id, "lse-a");
    assert_eq!(events2[1].invalidated_epoch, 3);
    assert_eq!(events2[1].new_floor_epoch, 4);

    // 新保持者トークンは有効、旧トークンは拒否
    engine
        .verify_fence(
            &key,
            &LeaseToken {
                lease_id: "lse-b".to_owned(),
                lease_epoch: 5,
            },
        )
        .await
        .expect("new holder valid");
    assert!(engine.verify_fence(&key, &token_a).await.is_err());

    // list_leases フィルタ検証
    let live = engine
        .list_leases(&LeaseListFilter {
            target_id: Some("srv-rev".to_owned()),
            include_ended: false,
            ..Default::default()
        })
        .await
        .expect("list live");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].lease_id, "lse-b");
}

#[test]
fn secret_masker_redacts_all_sensitive_patterns() {
    let masker = SecretMasker::new();

    // 1. URL 認証情報
    let url_masked = masker.mask("psql postgres://admin:s3cr3tPass@db.internal:5432/prod");
    assert_eq!(
        url_masked,
        "psql postgres://[REDACTED]@db.internal:5432/prod"
    );
    assert!(!url_masked.contains("s3cr3tPass"));

    // 2. 環境変数代入
    let env_masked = mask_audit_summary(
        "OPENAI_API_KEY=sk-proj-abc123456789 MYSQL_PWD=supersecret DB_TOKEN='tok_999' MY_PASSWORD=\"pw123\" ls",
    );
    assert!(env_masked.contains("OPENAI_API_KEY=[REDACTED]"));
    assert!(env_masked.contains("MYSQL_PWD=[REDACTED]"));
    assert!(env_masked.contains("DB_TOKEN=[REDACTED]"));
    assert!(env_masked.contains("MY_PASSWORD=[REDACTED]"));
    assert!(!env_masked.contains("supersecret"));
    assert!(!env_masked.contains("tok_999"));
    assert!(!env_masked.contains("pw123"));

    // 3. CLI フラグ & Bearer トークン
    let cli_masked = masker.mask(
        "curl -H 'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig' --token mytok123 --password=hiddenpw -p=mysqlpw -p 22",
    );
    assert!(cli_masked.contains("Bearer [REDACTED]"));
    assert!(cli_masked.contains("--token [REDACTED]"));
    assert!(cli_masked.contains("--password=[REDACTED]"));
    assert!(cli_masked.contains("-p=[REDACTED]"));
    // SSH のポート指定 `-p 22` は壊さないこと
    assert!(cli_masked.contains("-p 22"));
    assert!(!cli_masked.contains("eyJhbGciOiJIUzI1NiJ9"));
    assert!(!cli_masked.contains("mytok123"));
    assert!(!cli_masked.contains("hiddenpw"));
    assert!(!cli_masked.contains("mysqlpw"));

    // 4. PEM 秘密鍵ブロック
    let pem_input = "cat <<EOF\n-----BEGIN OPENSSH PRIVATE KEY-----\nMIIEpAIBAAKCAQEAsecretkeydata\n-----END OPENSSH PRIVATE KEY-----\nEOF";
    let pem_masked = masker.mask(pem_input);
    assert!(pem_masked.contains("[REDACTED_PRIVATE_KEY]"));
    assert!(!pem_masked.contains("secretkeydata"));

    // 5. 既知 API キープレフィックス
    let keys_input = "keys: sk-live-1234567890abcdef ghp_1234567890abcdefghij AIzaSyD1234567890abcdef12345678 AKIAIOSFODNN7EXAMPLE xoxb-1234567890-abcdef";
    let keys_masked = masker.mask(keys_input);
    assert!(!keys_masked.contains("sk-live-"));
    assert!(!keys_masked.contains("ghp_"));
    assert!(!keys_masked.contains("AIzaSyD"));
    assert!(!keys_masked.contains("AKIAIOSFODNN7EXAMPLE"));
    assert!(!keys_masked.contains("xoxb-"));
}

#[tokio::test]
async fn startup_recovery_expires_owned_leases_and_promotes_waiters() {
    let storage = SqliteStorage::open_in_memory().await.expect("open memory");
    storage
        .create_remote_target(&sample_target("srv-rec", false))
        .await
        .expect("create target");

    let engine = LeaseEngine::with_sqlite(storage.clone(), "daemon-crash-1");
    let observer = Arc::new(RecordingObserver::default());
    engine
        .register_observer(Arc::clone(&observer) as Arc<dyn LeaseFenceObserver>)
        .await;

    let mut req1 = sample_req(
        "lse-old",
        "srv-rec",
        "deploy",
        "*",
        LeaseConflictPolicy::AutoQueue,
        60_000,
        10_000,
    );
    req1.owner_daemon_id = "daemon-crash-1".to_owned();
    let first = engine.acquire(req1, 1_000).await.expect("first");
    assert_eq!(first.lease.lease_epoch, 1);

    let mut req2 = sample_req(
        "lse-next",
        "srv-rec",
        "deploy",
        "*",
        LeaseConflictPolicy::AutoQueue,
        60_000,
        10_000,
    );
    req2.owner_daemon_id = "daemon-other-2".to_owned();
    let second = engine.acquire(req2, 1_100).await.expect("second");
    assert_eq!(second.lease.state, LeaseState::Queued);

    let rec = engine.recover_on_startup(5_000).await.expect("recover");
    assert_eq!(rec.expired.len(), 1);
    assert_eq!(rec.expired[0].lease_id, "lse-old");
    assert_eq!(rec.expired[0].new_floor_epoch, 2);
    assert_eq!(rec.promoted.len(), 1);
    assert_eq!(rec.promoted[0].lease_id, "lse-next");
    assert_eq!(rec.promoted[0].lease_epoch, 3);
    assert_eq!(observer.snapshot().await.len(), 1);
}

#[tokio::test]
async fn heartbeat_rejects_expired_active_and_grace_leases_without_tick() {
    // --- InMemory バックエンド検証 ---
    let (mem_engine, _store) = LeaseEngine::in_memory("daemon-mem");
    let acq_active = mem_engine
        .acquire(
            sample_req(
                "mem-active",
                "srv-exp",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                5_000,
                2_000,
            ),
            1_000,
        )
        .await
        .expect("acquire mem active");
    let tok_active = acq_active.token.expect("tok active");
    let key = LeaseKey {
        target_id: "srv-exp".to_owned(),
        os_user: "deploy".to_owned(),
        scope: "*".to_owned(),
    };

    // tick 未実行でも expires_at_ms (6_000) 以上での heartbeat は拒否
    let err = mem_engine
        .heartbeat(&tok_active, Some(&key), None, 6_000)
        .await
        .expect_err("expired active heartbeat must fail");
    assert_eq!(err.error_code(), ErrorCode::LeaseFencingRejected);

    // GracePeriod 遷移後、grace_until_ms (6_500) 以上での heartbeat も tick 未実行で拒否
    let gp = mem_engine
        .mark_grace_period("mem-active", 4_500)
        .await
        .expect("mark grace");
    assert_eq!(gp.lease.grace_until_ms, Some(6_500));
    let err = mem_engine
        .heartbeat(&tok_active, Some(&key), None, 6_500)
        .await
        .expect_err("expired grace heartbeat must fail");
    assert_eq!(err.error_code(), ErrorCode::LeaseFencingRejected);

    // --- SQLite バックエンド検証 ---
    let storage = SqliteStorage::open_in_memory().await.expect("open memory");
    storage
        .create_remote_target(&sample_target("srv-exp", false))
        .await
        .expect("create target");
    let sql_engine = LeaseEngine::with_sqlite(storage, "daemon-sql");

    let acq_sql = sql_engine
        .acquire(
            sample_req(
                "sql-active",
                "srv-exp",
                "deploy",
                "*",
                LeaseConflictPolicy::AutoQueue,
                5_000,
                2_000,
            ),
            1_000,
        )
        .await
        .expect("acquire sql active");
    let tok_sql = acq_sql.token.expect("tok sql");

    let err = sql_engine
        .heartbeat(&tok_sql, Some(&key), None, 6_000)
        .await
        .expect_err("sqlite expired active heartbeat must fail");
    assert_eq!(err.error_code(), ErrorCode::LeaseFencingRejected);

    let gp_sql = sql_engine
        .mark_grace_period("sql-active", 4_500)
        .await
        .expect("mark grace sql");
    assert_eq!(gp_sql.lease.grace_until_ms, Some(6_500));
    let err = sql_engine
        .heartbeat(&tok_sql, Some(&key), None, 6_500)
        .await
        .expect_err("sqlite expired grace heartbeat must fail");
    assert_eq!(err.error_code(), ErrorCode::LeaseFencingRejected);
}

#[tokio::test]
async fn list_leases_preserves_true_queue_position_when_filtered() {
    // --- InMemory バックエンド ---
    let (mem_engine, _store) = LeaseEngine::in_memory("daemon-q");
    for (id, ses, ts) in [
        ("q-1", "ses-a", 1_000u64),
        ("q-2", "ses-b", 1_100),
        ("q-3", "ses-c", 1_200),
    ] {
        let mut req = sample_req(
            id,
            "srv-q",
            "deploy",
            "*",
            LeaseConflictPolicy::AutoQueue,
            60_000,
            5_000,
        );
        req.session_id = Some(ses.to_owned());
        mem_engine.acquire(req, ts).await.expect("acquire mem");
    }

    let filtered_mem = mem_engine
        .list_leases(&LeaseListFilter {
            session_id: Some("ses-c".to_owned()),
            ..Default::default()
        })
        .await
        .expect("list filtered mem");
    assert_eq!(filtered_mem.len(), 1);
    assert_eq!(filtered_mem[0].lease_id, "q-3");
    assert_eq!(filtered_mem[0].queue_position, Some(2));

    // --- SQLite バックエンド ---
    let storage = SqliteStorage::open_in_memory().await.expect("open memory");
    for ws in ["ws-a", "ws-b", "ws-c"] {
        storage
            .create_workspace(&WorkspaceRecord {
                workspace_id: ws.to_owned(),
                name: format!("Workspace {ws}"),
                root_path: format!("/repos/{ws}"),
                is_git_repo: true,
                dock_layout_json: None,
                sort_order: 0,
                is_collapsed: false,
                is_scratch: None,
                root_missing: None,
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
            })
            .await
            .expect("create workspace");
    }
    storage
        .create_remote_target(&sample_target("srv-q", false))
        .await
        .expect("create target");
    let sql_engine = LeaseEngine::with_sqlite(storage, "daemon-q");

    for (id, ws, ts) in [
        ("sq-1", "ws-a", 1_000u64),
        ("sq-2", "ws-b", 1_100),
        ("sq-3", "ws-c", 1_200),
    ] {
        let mut req = sample_req(
            id,
            "srv-q",
            "deploy",
            "*",
            LeaseConflictPolicy::AutoQueue,
            60_000,
            5_000,
        );
        req.workspace_id = Some(ws.to_owned());
        sql_engine.acquire(req, ts).await.expect("acquire sql");
    }

    let filtered_sql = sql_engine
        .list_leases(&LeaseListFilter {
            workspace_id: Some("ws-c".to_owned()),
            ..Default::default()
        })
        .await
        .expect("list filtered sql");
    assert_eq!(filtered_sql.len(), 1);
    assert_eq!(filtered_sql[0].lease_id, "sq-3");
    assert_eq!(filtered_sql[0].queue_position, Some(2));
}

#[test]
fn secret_masker_covers_extended_patterns_unicode_and_avoids_false_positives() {
    let masker = SecretMasker::new();

    // 1. 拡張 env_assignment + 誤検知防止
    let env_input = "PATH=/usr/bin KEYBOARD=jp DB_PASSWORD_1=secret123 GITHUB_TOKEN_PROD=gh_prod_val TOKEN=t1 SECRET=s1 APIKEY=ak1 API_KEY_2=ak2 run";
    let env_masked = masker.mask(env_input);
    assert!(env_masked.contains("PATH=/usr/bin"));
    assert!(env_masked.contains("KEYBOARD=jp"));
    assert!(env_masked.contains("DB_PASSWORD_1=[REDACTED]"));
    assert!(env_masked.contains("GITHUB_TOKEN_PROD=[REDACTED]"));
    assert!(env_masked.contains("TOKEN=[REDACTED]"));
    assert!(env_masked.contains("SECRET=[REDACTED]"));
    assert!(env_masked.contains("APIKEY=[REDACTED]"));
    assert!(env_masked.contains("API_KEY_2=[REDACTED]"));
    for leaked in ["secret123", "gh_prod_val", "=t1", "=s1", "=ak1", "=ak2"] {
        assert!(!env_masked.contains(leaked), "leaked: {leaked}");
    }

    // 2. auth_header（コロン含有・6文字未満トークン）
    let auth_input =
        "curl -H 'Authorization: Bearer tok:secret_part' -H 'Authorization: Basic abc'";
    let auth_masked = masker.mask(auth_input);
    assert_eq!(
        auth_masked,
        "curl -H 'Authorization: Bearer [REDACTED]' -H 'Authorization: Basic [REDACTED]'"
    );

    // 3. cli_long_flag（接頭辞付き・アンダースコア区切り）
    let cli_input = "tool --db-password=secret1 --client-secret=secret2 --api_key=secret3 --private_key /etc/key.pem";
    let cli_masked = masker.mask(cli_input);
    assert_eq!(
        cli_masked,
        "tool --db-password=[REDACTED] --client-secret=[REDACTED] --api_key=[REDACTED] --private_key [REDACTED]"
    );

    // 4. url_credentials（user:pass@ と単一トークン@ の双方）
    let url_input = "git clone https://my_pat_token@github.com/org/repo.git && psql postgres://u:p@db.local/app";
    let url_masked = masker.mask(url_input);
    assert_eq!(
        url_masked,
        "git clone https://[REDACTED]@github.com/org/repo.git && psql postgres://[REDACTED]@db.local/app"
    );

    // 5. 非 ASCII（日本語）混在文字列 & 未閉鎖 PEM ブロック
    let jp_input = "デプロイ実行: DB_PASSWORD_1=ひみつ123 --client-secret=秘密トークン Authorization: Bearer abc";
    let jp_masked = masker.mask(jp_input);
    assert!(jp_masked.contains("デプロイ実行:"));
    assert!(jp_masked.contains("DB_PASSWORD_1=[REDACTED]"));
    assert!(jp_masked.contains("--client-secret=[REDACTED]"));
    assert!(jp_masked.contains("Bearer [REDACTED]"));
    assert!(!jp_masked.contains("ひみつ123"));
    assert!(!jp_masked.contains("秘密トークン"));

    let unclosed_pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAleaked";
    assert_eq!(masker.mask(unclosed_pem), "[REDACTED_PRIVATE_KEY]");
}

#[test]
fn scopes_conflict_handles_unnormalized_workdir_inputs_safely() {
    assert!(scopes_conflict("workdir:/srv//app/", "workdir:/srv/app"));
    assert!(scopes_conflict(
        "workdir:/srv//app/",
        "workdir:/srv/app/sub"
    ));
    assert!(scopes_conflict(
        "workdir:/srv/app/sub",
        "workdir:/srv//app/"
    ));
    assert!(!scopes_conflict("workdir:/srv//app/", "workdir:/srv/app2"));
    assert!(scopes_conflict("workdir:///", "workdir:/srv/app"));
}
