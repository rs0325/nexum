use nexum_contracts::{
    AttentionKind, DaemonEvent, ExecutionTarget, ImportContinuationMode, ImportSourceKind,
    ImportedSessionRecord, NormalizedAgentEvent, PersistedSessionEvent, SessionStatus,
    SessionSummary, TurnStopReason, WebhookKind, WorkspaceRecord, WsServerEnvelope,
};
use nexum_storage::{
    ImportSessionAtomicInput, ImportSessionMessageInput, NewPairingToken, NewPasskeyCredential,
    NewRemoteSession, NewWebAuthnChallenge, PasskeySignCountUpdate, PushVapidMetaRecord,
    SqliteStorage, StorageError, UpsertPushSubscription, UpsertPushWebhook, WebAuthnCeremonyKind,
};
use tempfile::TempDir;

async fn open_temp_storage() -> (TempDir, SqliteStorage) {
    let dir = TempDir::new().expect("create temp dir");
    let db_path = dir.path().join("nexum.db");
    let storage = SqliteStorage::open(&db_path)
        .await
        .expect("open sqlite storage");
    (dir, storage)
}

#[tokio::test]
async fn ペアリングトークンと登録チケットが原子的単回消費と期限切れ拒否を満たす() {
    let (_dir, storage) = open_temp_storage().await;

    let created = storage
        .create_pairing_token(&NewPairingToken {
            pairing_id: "pair_1".to_owned(),
            token_sha256: "tok_hash_1".to_owned(),
            rp_id: "host.ts.net".to_owned(),
            rp_origin: "https://host.ts.net".to_owned(),
            device_label_hint: Some("Phone".to_owned()),
            created_at_ms: 1_000,
            expires_at_ms: 61_000,
        })
        .await
        .expect("create pairing token");
    assert_eq!(created.pairing_id, "pair_1");

    // 期限切れ時刻では引換不可
    let expired = storage
        .redeem_pairing_token_atomic("tok_hash_1", "ticket_hash_expired", 61_000, 120_000)
        .await
        .expect("redeem expired");
    assert!(expired.is_none());

    // 期限内なら初回のみ成功
    let redeemed = storage
        .redeem_pairing_token_atomic("tok_hash_1", "ticket_hash_1", 10_000, 120_000)
        .await
        .expect("redeem valid")
        .expect("must succeed first time");
    assert_eq!(redeemed.redeemed_at_ms, Some(10_000));
    assert_eq!(
        redeemed.registration_ticket_sha256.as_deref(),
        Some("ticket_hash_1")
    );
    assert_eq!(redeemed.ticket_expires_at_ms, Some(130_000));

    // 2 回目の引換は拒否
    let second = storage
        .redeem_pairing_token_atomic("tok_hash_1", "ticket_hash_2", 11_000, 120_000)
        .await
        .expect("second redeem");
    assert!(second.is_none());

    // 登録チケットも期限切れ拒否・単回消費
    let expired_ticket = storage
        .consume_registration_ticket_atomic("ticket_hash_1", 130_000)
        .await
        .expect("expired ticket");
    assert!(expired_ticket.is_none());

    let consumed = storage
        .consume_registration_ticket_atomic("ticket_hash_1", 20_000)
        .await
        .expect("consume ticket")
        .expect("must succeed first time");
    assert_eq!(consumed.pairing_id, "pair_1");
    assert_eq!(consumed.ticket_consumed_at_ms, Some(20_000));
    assert_eq!(consumed.ticket_expires_at_ms, Some(130_000));

    let second_consume = storage
        .consume_registration_ticket_atomic("ticket_hash_1", 21_000)
        .await
        .expect("second consume");
    assert!(second_consume.is_none());

    // 登録チケット消費後に紐づく生体認証待機中の WebAuthn Challenge を作成しても、
    // prune_expired_pairing_tokens が親行をカスケード削除しないことを検証する
    storage
        .create_webauthn_challenge(&NewWebAuthnChallenge {
            challenge_id: "ch_pair_1".to_owned(),
            ceremony_kind: WebAuthnCeremonyKind::Register,
            challenge_b64url: "challenge_pair_1".to_owned(),
            rp_id: "host.ts.net".to_owned(),
            rp_origin: "https://host.ts.net".to_owned(),
            pairing_id: Some("pair_1".to_owned()),
            user_handle: "uh_pair_1".to_owned(),
            device_name: Some("Phone".to_owned()),
            created_at_ms: 20_000,
            expires_at_ms: 200_000,
        })
        .await
        .expect("create pairing challenge");

    // 期限切れ未引換トークンの掃除（pair_1 の ticket_expires_at_ms 超過後も有効 Challenge があれば保護）
    storage
        .create_pairing_token(&NewPairingToken {
            pairing_id: "pair_old".to_owned(),
            token_sha256: "tok_hash_old".to_owned(),
            rp_id: "host.ts.net".to_owned(),
            rp_origin: "https://host.ts.net".to_owned(),
            device_label_hint: None,
            created_at_ms: 1_000,
            expires_at_ms: 5_000,
        })
        .await
        .expect("create old pairing token");
    let pruned = storage
        .prune_expired_pairing_tokens(150_000)
        .await
        .expect("prune");
    assert_eq!(pruned, 1);

    // 保護された Challenge が生存しており正常に消費できる
    let consumed_ch = storage
        .consume_webauthn_challenge_atomic(
            "challenge_pair_1",
            WebAuthnCeremonyKind::Register,
            151_000,
        )
        .await
        .expect("consume surviving challenge")
        .expect("challenge must survive pairing token prune");
    assert_eq!(consumed_ch.challenge_id, "ch_pair_1");
}

#[tokio::test]
async fn webauthnチャレンジが種別一致と期限内かつ原子的単回消費を強制する() {
    let (_dir, storage) = open_temp_storage().await;

    storage
        .create_webauthn_challenge(&NewWebAuthnChallenge {
            challenge_id: "ch_1".to_owned(),
            ceremony_kind: WebAuthnCeremonyKind::Login,
            challenge_b64url: "challenge_val_1".to_owned(),
            rp_id: "host.ts.net".to_owned(),
            rp_origin: "https://host.ts.net".to_owned(),
            pairing_id: None,
            user_handle: "uh_1".to_owned(),
            device_name: None,
            created_at_ms: 1_000,
            expires_at_ms: 61_000,
        })
        .await
        .expect("create challenge");

    // 種別不一致は消費されない
    let wrong_kind = storage
        .consume_webauthn_challenge_atomic("challenge_val_1", WebAuthnCeremonyKind::Register, 5_000)
        .await
        .expect("wrong kind");
    assert!(wrong_kind.is_none());

    // 期限切れは消費されない
    let expired = storage
        .consume_webauthn_challenge_atomic("challenge_val_1", WebAuthnCeremonyKind::Login, 61_000)
        .await
        .expect("expired");
    assert!(expired.is_none());

    // 正常消費（初回のみ成功）
    let consumed = storage
        .consume_webauthn_challenge_atomic("challenge_val_1", WebAuthnCeremonyKind::Login, 10_000)
        .await
        .expect("consume")
        .expect("must succeed");
    assert_eq!(consumed.consumed_at_ms, Some(10_000));

    // 2 回目は拒否
    let replay = storage
        .consume_webauthn_challenge_atomic("challenge_val_1", WebAuthnCeremonyKind::Login, 11_000)
        .await
        .expect("replay");
    assert!(replay.is_none());

    // 未消費の有効 Challenge と期限切れ Challenge を追加して prune 挙動を検証
    storage
        .create_webauthn_challenge(&NewWebAuthnChallenge {
            challenge_id: "ch_expired".to_owned(),
            ceremony_kind: WebAuthnCeremonyKind::Login,
            challenge_b64url: "challenge_expired".to_owned(),
            rp_id: "host.ts.net".to_owned(),
            rp_origin: "https://host.ts.net".to_owned(),
            pairing_id: None,
            user_handle: "uh_1".to_owned(),
            device_name: None,
            created_at_ms: 1_000,
            expires_at_ms: 12_000,
        })
        .await
        .expect("create expired challenge");
    storage
        .create_webauthn_challenge(&NewWebAuthnChallenge {
            challenge_id: "ch_active".to_owned(),
            ceremony_kind: WebAuthnCeremonyKind::Login,
            challenge_b64url: "challenge_active".to_owned(),
            rp_id: "host.ts.net".to_owned(),
            rp_origin: "https://host.ts.net".to_owned(),
            pairing_id: None,
            user_handle: "uh_1".to_owned(),
            device_name: None,
            created_at_ms: 10_000,
            expires_at_ms: 90_000,
        })
        .await
        .expect("create active challenge");

    let pruned_challenges = storage
        .prune_expired_webauthn_challenges(20_000)
        .await
        .expect("prune challenges");
    assert_eq!(pruned_challenges, 2);

    assert!(
        storage
            .consume_webauthn_challenge_atomic(
                "challenge_active",
                WebAuthnCeremonyKind::Login,
                25_000
            )
            .await
            .expect("consume active after prune")
            .is_some()
    );
}

#[tokio::test]
async fn passkey端末一括失効が全リモートセッションとpush購読を原子的に無効化削除する() {
    let (_dir, storage) = open_temp_storage().await;

    assert!(!storage.has_active_passkeys().await.expect("has active"));

    storage
        .create_passkey_credential(&NewPasskeyCredential {
            device_id: "dev_1".to_owned(),
            credential_id: "cred_1".to_owned(),
            user_handle: "uh_1".to_owned(),
            public_key_cose: vec![0xa5, 0x01, 0x02],
            public_key_sec1: vec![0x04; 65],
            sign_count: 1,
            aaguid: "00000000-0000-0000-0000-000000000000".to_owned(),
            transports: vec!["internal".to_owned()],
            device_name: "Mobile 1".to_owned(),
            rp_id: "host.ts.net".to_owned(),
            created_at_ms: 1_000,
        })
        .await
        .expect("create passkey");

    assert!(storage.has_active_passkeys().await.expect("has active"));
    let loaded = storage
        .get_passkey_by_credential_id("cred_1")
        .await
        .expect("get passkey")
        .expect("exists");
    assert_eq!(loaded.sign_count, 1);

    assert_eq!(
        storage
            .update_passkey_sign_count_and_last_used("dev_1", 2, 2_000)
            .await
            .expect("update sign count"),
        PasskeySignCountUpdate::Updated
    );

    // リモートセッションを 2 本作成
    storage
        .create_remote_session(&NewRemoteSession {
            remote_session_id: "rses_1".to_owned(),
            session_token_sha256: "sess_hash_1".to_owned(),
            device_id: "dev_1".to_owned(),
            created_at_ms: 2_000,
            last_seen_at_ms: 2_000,
            expires_at_ms: 100_000,
        })
        .await
        .expect("create remote session 1");
    storage
        .create_remote_session(&NewRemoteSession {
            remote_session_id: "rses_2".to_owned(),
            session_token_sha256: "sess_hash_2".to_owned(),
            device_id: "dev_1".to_owned(),
            created_at_ms: 2_500,
            last_seen_at_ms: 2_500,
            expires_at_ms: 100_000,
        })
        .await
        .expect("create remote session 2");

    // 検証＆タッチ
    let touched = storage
        .validate_and_touch_remote_session("sess_hash_1", 5_000)
        .await
        .expect("validate session")
        .expect("must be valid");
    assert_eq!(touched.last_seen_at_ms, 5_000);

    // 端末一覧の active_session_count が 2 であること
    let devices = storage
        .list_passkey_devices(5_000)
        .await
        .expect("list devices");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].active_session_count, 2);

    // 端末に紐づく Push 購読を作成
    storage
        .upsert_push_subscription(&UpsertPushSubscription {
            subscription_id: "sub_1".to_owned(),
            device_id: Some("dev_1".to_owned()),
            endpoint: "https://push.example.invalid/send/1".to_owned(),
            p256dh_b64url: "p256dh_val".to_owned(),
            auth_b64url: "auth_val".to_owned(),
            enabled_kinds: vec![AttentionKind::ToolApproval, AttentionKind::SecretInput],
            now_ms: 3_000,
        })
        .await
        .expect("upsert push sub");

    // 端末を一括失効
    let outcome = storage
        .revoke_passkey_device_atomic("dev_1", 6_000)
        .await
        .expect("revoke device");
    assert!(outcome.revoked);
    assert_eq!(outcome.revoked_session_ids.len(), 2);
    assert_eq!(outcome.removed_subscription_ids, vec!["sub_1".to_owned()]);
    assert_eq!(outcome.removed_subscription_count, 1);

    // 失効後はセッション検証が失敗し、Push 購読も空・有効 Passkey も false
    assert!(
        storage
            .validate_and_touch_remote_session("sess_hash_1", 7_000)
            .await
            .expect("validate after revoke")
            .is_none()
    );
    assert!(
        storage
            .list_push_subscriptions()
            .await
            .expect("list push")
            .is_empty()
    );
    assert!(!storage.has_active_passkeys().await.expect("has active"));

    let devices_after_revoke = storage
        .list_passkey_devices(7_000)
        .await
        .expect("list devices after revoke");
    assert_eq!(devices_after_revoke[0].active_session_count, 0);
}

#[tokio::test]
async fn passkey_sign_count単調性検証とクローン検知と有効一覧フィルタが動作する() {
    let (_dir, storage) = open_temp_storage().await;

    // 0 -> 0 許容の検証用端末
    storage
        .create_passkey_credential(&NewPasskeyCredential {
            device_id: "dev_zero".to_owned(),
            credential_id: "cred_zero".to_owned(),
            user_handle: "uh_zero".to_owned(),
            public_key_cose: vec![0xa5],
            public_key_sec1: vec![0x04; 65],
            sign_count: 0,
            aaguid: "00000000-0000-0000-0000-000000000000".to_owned(),
            transports: vec!["internal".to_owned()],
            device_name: "Zero Counter Device".to_owned(),
            rp_id: "alpha.ts.net".to_owned(),
            created_at_ms: 1_000,
        })
        .await
        .expect("create zero passkey");

    storage
        .create_passkey_credential(&NewPasskeyCredential {
            device_id: "dev_mono".to_owned(),
            credential_id: "cred_mono".to_owned(),
            user_handle: "uh_mono".to_owned(),
            public_key_cose: vec![0xa5],
            public_key_sec1: vec![0x04; 65],
            sign_count: 5,
            aaguid: "00000000-0000-0000-0000-000000000000".to_owned(),
            transports: vec!["hybrid".to_owned()],
            device_name: "Monotonic Device".to_owned(),
            rp_id: "beta.ts.net".to_owned(),
            created_at_ms: 2_000,
        })
        .await
        .expect("create mono passkey");

    // 0 -> 0 は許容（署名カウンタ未実装の認証器向け）
    assert_eq!(
        storage
            .update_passkey_sign_count_and_last_used("dev_zero", 0, 3_000)
            .await
            .expect("0 -> 0"),
        PasskeySignCountUpdate::Updated
    );
    // last_used_at_ms は逆行しない
    assert_eq!(
        storage
            .update_passkey_sign_count_and_last_used("dev_zero", 0, 2_000)
            .await
            .expect("0 -> 0 older timestamp"),
        PasskeySignCountUpdate::Updated
    );
    let zero_after = storage
        .get_passkey_by_credential_id("cred_zero")
        .await
        .expect("get zero")
        .expect("exists");
    assert_eq!(zero_after.last_used_at_ms, Some(3_000));

    // 5 -> 5 はクローン検知で拒否
    assert_eq!(
        storage
            .update_passkey_sign_count_and_last_used("dev_mono", 5, 4_000)
            .await
            .expect("5 -> 5"),
        PasskeySignCountUpdate::CloneDetected {
            stored: 5,
            received: 5,
        }
    );

    // 5 -> 7 は単調増加で更新
    assert_eq!(
        storage
            .update_passkey_sign_count_and_last_used("dev_mono", 7, 5_000)
            .await
            .expect("5 -> 7"),
        PasskeySignCountUpdate::Updated
    );

    // 7 -> 6 は巻き戻しクローン検知で拒否（DB の sign_count は 7 のまま維持）
    assert_eq!(
        storage
            .update_passkey_sign_count_and_last_used("dev_mono", 6, 6_000)
            .await
            .expect("7 -> 6"),
        PasskeySignCountUpdate::CloneDetected {
            stored: 7,
            received: 6,
        }
    );
    let mono_after = storage
        .get_passkey_by_credential_id("cred_mono")
        .await
        .expect("get mono")
        .expect("exists");
    assert_eq!(mono_after.sign_count, 7);
    assert_eq!(mono_after.last_used_at_ms, Some(5_000));

    // list_active_passkey_credentials の rp_id 絞り込みと降順ソート
    let all_active = storage
        .list_active_passkey_credentials(None)
        .await
        .expect("list all active");
    assert_eq!(all_active.len(), 2);
    assert_eq!(all_active[0].device_id, "dev_mono");
    assert_eq!(all_active[1].device_id, "dev_zero");

    let alpha_only = storage
        .list_active_passkey_credentials(Some("alpha.ts.net"))
        .await
        .expect("list alpha active");
    assert_eq!(alpha_only.len(), 1);
    assert_eq!(alpha_only[0].device_id, "dev_zero");

    // 失効後は NotFoundOrRevoked となり active 一覧からも除外される
    storage
        .revoke_passkey_device_atomic("dev_mono", 7_000)
        .await
        .expect("revoke mono");
    assert_eq!(
        storage
            .update_passkey_sign_count_and_last_used("dev_mono", 8, 8_000)
            .await
            .expect("revoked update"),
        PasskeySignCountUpdate::NotFoundOrRevoked
    );
    assert_eq!(
        storage
            .update_passkey_sign_count_and_last_used("dev_missing", 1, 8_000)
            .await
            .expect("missing update"),
        PasskeySignCountUpdate::NotFoundOrRevoked
    );
    assert_eq!(
        storage
            .list_active_passkey_credentials(None)
            .await
            .expect("list after revoke")
            .len(),
        1
    );
}

#[tokio::test]
async fn vapidメタとpush購読とwebhookのcrudおよび配信記録が正常動作する() {
    let (_dir, storage) = open_temp_storage().await;

    assert!(storage.get_vapid_meta().await.expect("get vapid").is_none());
    let vapid = storage
        .upsert_vapid_meta(&PushVapidMetaRecord {
            public_key_b64url: "BPubKeyExample".to_owned(),
            subject: "mailto:admin@example.invalid".to_owned(),
            secret_storage_kind: "keyring".to_owned(),
            created_at_ms: 1_000,
            rotated_at_ms: 1_000,
        })
        .await
        .expect("upsert vapid");
    assert_eq!(vapid.public_key_b64url, "BPubKeyExample");

    // Push 購読 Upsert & Debug マスク & 個別取得 & 種別フィルタ & 配信記録 & 削除
    let sub_input = UpsertPushSubscription {
        subscription_id: "sub_a".to_owned(),
        device_id: None,
        endpoint: "https://push.example.invalid/ep/secret-endpoint-canary".to_owned(),
        p256dh_b64url: "k1".to_owned(),
        auth_b64url: "secret-auth-canary".to_owned(),
        enabled_kinds: vec![AttentionKind::ToolApproval],
        now_ms: 1_000,
    };
    let input_debug = format!("{sub_input:?}");
    assert!(!input_debug.contains("secret-endpoint-canary"));
    assert!(!input_debug.contains("secret-auth-canary"));
    assert!(input_debug.contains("[redacted]"));

    let sub = storage
        .upsert_push_subscription(&sub_input)
        .await
        .expect("upsert sub");
    assert_eq!(sub.consecutive_failures, 0);
    let stored_debug = format!("{sub:?}");
    assert!(!stored_debug.contains("secret-endpoint-canary"));
    assert!(!stored_debug.contains("secret-auth-canary"));
    assert!(stored_debug.contains("[redacted]"));

    let fetched_sub = storage
        .get_push_subscription("sub_a")
        .await
        .expect("get push sub")
        .expect("sub_a must exist");
    assert_eq!(fetched_sub.subscription_id, "sub_a");
    assert!(
        storage
            .get_push_subscription("sub_missing")
            .await
            .expect("get missing push sub")
            .is_none()
    );

    assert_eq!(
        storage
            .list_push_subscriptions_for_kind(AttentionKind::ToolApproval)
            .await
            .expect("for tool")
            .len(),
        1
    );
    assert!(
        storage
            .list_push_subscriptions_for_kind(AttentionKind::SecretInput)
            .await
            .expect("for secret")
            .is_empty()
    );

    assert!(
        storage
            .record_push_subscription_delivery("sub_a", false, 2_000, Some("timeout"))
            .await
            .expect("record failure")
    );
    let after_fail = storage.list_push_subscriptions().await.expect("list");
    assert_eq!(after_fail[0].consecutive_failures, 1);
    assert_eq!(
        after_fail[0].last_failure_reason.as_deref(),
        Some("timeout")
    );

    assert!(
        storage
            .record_push_subscription_delivery("sub_a", true, 3_000, None)
            .await
            .expect("record success")
    );
    let after_ok = storage.list_push_subscriptions().await.expect("list");
    assert_eq!(after_ok[0].consecutive_failures, 0);
    assert_eq!(after_ok[0].last_success_at_ms, Some(3_000));

    assert!(
        storage
            .delete_push_subscription_by_endpoint(
                "https://push.example.invalid/ep/secret-endpoint-canary"
            )
            .await
            .expect("delete by endpoint")
    );

    // Webhook Upsert & 配信記録 & 削除
    let wh = storage
        .upsert_push_webhook(&UpsertPushWebhook {
            webhook_id: "wh_1".to_owned(),
            kind: WebhookKind::Discord,
            name: "Ops Alerts".to_owned(),
            masked_url: "https://discord.com/api/webhooks/***".to_owned(),
            secret_ref: "push.webhook.wh_1".to_owned(),
            enabled: true,
            enabled_kinds: vec![AttentionKind::StageOrBudgetGate],
            now_ms: 1_000,
        })
        .await
        .expect("upsert webhook");
    assert_eq!(wh.record.kind, WebhookKind::Discord);
    assert_eq!(
        storage.list_push_webhooks().await.expect("list wh").len(),
        1
    );

    assert!(
        storage
            .record_push_webhook_delivery("wh_1", Some(204), 4_000, None)
            .await
            .expect("record wh delivery")
    );
    let fetched_wh = storage
        .get_push_webhook("wh_1")
        .await
        .expect("get wh")
        .expect("exists");
    assert_eq!(fetched_wh.record.last_status_code, Some(204));

    let deleted_secret_ref = storage
        .delete_push_webhook("wh_1")
        .await
        .expect("delete wh")
        .expect("returned secret_ref");
    assert_eq!(deleted_secret_ref, "push.webhook.wh_1");
}

#[tokio::test]
async fn セッション原子的インポートがfts5検索と重複拒否と末尾メッセージ抽出を満たす() {
    let (_dir, storage) = open_temp_storage().await;

    storage
        .create_workspace(&WorkspaceRecord {
            workspace_id: "ws_1".to_owned(),
            name: "Repo".to_owned(),
            root_path: "/repo".to_owned(),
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

    let session = SessionSummary {
        session_id: "ses_imp_1".to_owned(),
        workspace_id: "ws_1".to_owned(),
        driver_id: "acp:codex".to_owned(),
        title: "Imported Codex Session".to_owned(),
        status: SessionStatus::Idle,
        target: ExecutionTarget::Local {
            working_dir: "/repo".to_owned(),
        },
        external_session_id: Some("up_123".to_owned()),
        parent_session_id: None,
        harness_name: None,
        harness_role: None,
        workflow_run_id: None,
        workflow_stage_id: None,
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
        last_error: None,
        created_at_ms: 1_000,
        updated_at_ms: 2_000,
    };

    let events = vec![
        PersistedSessionEvent {
            seq_id: 10,
            session_id: "ses_imp_1".to_owned(),
            turn_id: Some("turn_1".to_owned()),
            event: NormalizedAgentEvent::UserMessage {
                turn_id: "turn_1".to_owned(),
                content: "Please inspect quantum_canary_token architecture".to_owned(),
                attachments: None,
            },
            created_at_ms: 1_001,
        },
        PersistedSessionEvent {
            seq_id: 11,
            session_id: "ses_imp_1".to_owned(),
            turn_id: Some("turn_1".to_owned()),
            event: NormalizedAgentEvent::TurnFinished {
                turn_id: "turn_1".to_owned(),
                stop_reason: TurnStopReason::Completed,
            },
            created_at_ms: 1_002,
        },
    ];

    let messages = vec![
        ImportSessionMessageInput {
            turn_id: "turn_1".to_owned(),
            role: "user".to_owned(),
            content: "Please inspect quantum_canary_token architecture".to_owned(),
            seq_id: 10,
            created_at_ms: 1_001,
        },
        ImportSessionMessageInput {
            turn_id: "turn_1".to_owned(),
            role: "assistant".to_owned(),
            content: "Inspected quantum_canary_token and verified invariants.".to_owned(),
            seq_id: 11,
            created_at_ms: 1_002,
        },
    ];

    let import_record = ImportedSessionRecord {
        import_id: "imp_1".to_owned(),
        session_id: "ses_imp_1".to_owned(),
        workspace_id: "ws_1".to_owned(),
        source_kind: ImportSourceKind::Codex,
        source_session_key: "codex:up_123".to_owned(),
        source_file_sha256: "sha256hex".to_owned(),
        source_display_hint: "rollout-123.jsonl".to_owned(),
        upstream_session_id: Some("up_123".to_owned()),
        native_resume_supported: true,
        native_resume_driver_id: Some("acp:codex".to_owned()),
        imported_turn_count: 1,
        imported_message_count: 2,
        imported_event_count: 2,
        imported_at_ms: 2_000,
    };

    // 不正なイベント（seq_id == 0 や session_id 不一致）は拒否される
    let zero_seq_err = storage
        .import_session_atomic(&ImportSessionAtomicInput {
            session: SessionSummary {
                session_id: "ses_bad_seq".to_owned(),
                ..session.clone()
            },
            events: vec![PersistedSessionEvent {
                seq_id: 0,
                session_id: "ses_bad_seq".to_owned(),
                turn_id: None,
                event: NormalizedAgentEvent::TurnFinished {
                    turn_id: "t0".to_owned(),
                    stop_reason: TurnStopReason::Completed,
                },
                created_at_ms: 1_000,
            }],
            messages: Vec::new(),
            import_record: ImportedSessionRecord {
                import_id: "imp_bad_seq".to_owned(),
                session_id: "ses_bad_seq".to_owned(),
                source_session_key: "codex:bad_seq".to_owned(),
                ..import_record.clone()
            },
            self_handover_upto_seq_id: None,
            continuation_mode: ImportContinuationMode::NativeResume,
            source_provider_hint: None,
        })
        .await
        .expect_err("seq_id == 0 must fail");
    assert!(matches!(zero_seq_err, StorageError::InvalidData(_)));

    let mismatch_sid_err = storage
        .import_session_atomic(&ImportSessionAtomicInput {
            session: SessionSummary {
                session_id: "ses_bad_sid".to_owned(),
                ..session.clone()
            },
            events: vec![PersistedSessionEvent {
                seq_id: 1,
                session_id: "ses_other".to_owned(),
                turn_id: None,
                event: NormalizedAgentEvent::TurnFinished {
                    turn_id: "t0".to_owned(),
                    stop_reason: TurnStopReason::Completed,
                },
                created_at_ms: 1_000,
            }],
            messages: Vec::new(),
            import_record: ImportedSessionRecord {
                import_id: "imp_bad_sid".to_owned(),
                session_id: "ses_bad_sid".to_owned(),
                source_session_key: "codex:bad_sid".to_owned(),
                ..import_record.clone()
            },
            self_handover_upto_seq_id: None,
            continuation_mode: ImportContinuationMode::NativeResume,
            source_provider_hint: None,
        })
        .await
        .expect_err("mismatched event session_id must fail");
    assert!(matches!(mismatch_sid_err, StorageError::InvalidData(_)));

    let (saved_rec, saved_ses) = storage
        .import_session_atomic(&ImportSessionAtomicInput {
            session: session.clone(),
            events: events.clone(),
            messages: messages.clone(),
            import_record: import_record.clone(),
            self_handover_upto_seq_id: None,
            continuation_mode: ImportContinuationMode::NativeResume,
            source_provider_hint: Some("acp:codex".to_owned()),
        })
        .await
        .expect("import atomic");
    assert_eq!(saved_rec.import_id, "imp_1");
    assert_eq!(saved_ses.session_id, "ses_imp_1");

    // import_session_atomic 直後に current_max_seq_id() がインポート済み最大 seq_id (11) を返し、
    // 続く append_session_event_with_replay(max + 1) が衝突せず成功する
    let max_seq = storage.current_max_seq_id().await.expect("max seq");
    assert_eq!(max_seq, 11);
    let next_seq = max_seq + 1;
    let next_event = PersistedSessionEvent {
        seq_id: next_seq,
        session_id: "ses_imp_1".to_owned(),
        turn_id: Some("turn_2".to_owned()),
        event: NormalizedAgentEvent::UserMessage {
            turn_id: "turn_2".to_owned(),
            content: "follow-up after import".to_owned(),
            attachments: None,
        },
        created_at_ms: 3_000,
    };
    let next_envelope = WsServerEnvelope {
        seq_id: next_seq,
        timestamp_ms: 3_000,
        event: DaemonEvent::AgentEvent {
            session_id: "ses_imp_1".to_owned(),
            event: next_event.event.clone(),
        },
    };
    storage
        .append_session_event_with_replay(&next_event, &next_envelope)
        .await
        .expect("append after import must not collide");
    assert_eq!(
        storage.current_max_seq_id().await.expect("max seq after"),
        next_seq
    );

    // FTS5 検索ヒット検証
    let hits = storage
        .search_messages(Some("ws_1"), "quantum_canary_token", 10)
        .await
        .expect("fts search");
    assert_eq!(hits.len(), 2);

    // 既インポート検索と一覧
    assert!(
        storage
            .find_imported_session_by_key("ws_1", "codex:up_123")
            .await
            .expect("find by key")
            .is_some()
    );
    assert_eq!(
        storage
            .list_imported_sessions(Some("ws_1"))
            .await
            .expect("list imported")
            .len(),
        1
    );

    // 重複 source_session_key は Conflict で拒否（かつセッションもロールバック）
    let dup_err = storage
        .import_session_atomic(&ImportSessionAtomicInput {
            session: SessionSummary {
                session_id: "ses_imp_dup".to_owned(),
                ..session
            },
            events: Vec::new(),
            messages: Vec::new(),
            import_record: ImportedSessionRecord {
                import_id: "imp_dup".to_owned(),
                session_id: "ses_imp_dup".to_owned(),
                ..import_record
            },
            self_handover_upto_seq_id: None,
            continuation_mode: ImportContinuationMode::NativeResume,
            source_provider_hint: None,
        })
        .await
        .expect_err("duplicate source_session_key must fail");
    assert!(matches!(dup_err, StorageError::Conflict(_)));
    assert!(
        storage
            .get_session("ses_imp_dup")
            .await
            .expect("check rollback")
            .is_none()
    );

    // 末尾メッセージ抽出（全件収まるサイズと末尾 1 件のみ収まるサイズ）
    let all_tail = storage
        .list_session_messages_tail("ses_imp_1", 32 * 1024)
        .await
        .expect("tail full");
    assert_eq!(all_tail.len(), 2);
    assert_eq!(all_tail[0].role, "user");
    assert_eq!(all_tail[1].role, "assistant");

    let small_tail = storage
        .list_session_messages_tail("ses_imp_1", 70)
        .await
        .expect("tail small");
    assert_eq!(small_tail.len(), 1);
    assert_eq!(small_tail[0].role, "assistant");
}

#[tokio::test]
async fn migration_0008_自己引継ぎ水位カーソルとseq上限付き末尾抽出が正常動作する() {
    let (_dir, storage) = open_temp_storage().await;

    storage
        .create_workspace(&WorkspaceRecord {
            workspace_id: "ws_dh".to_owned(),
            name: "DirectHandoverRepo".to_owned(),
            root_path: "/repo-dh".to_owned(),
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

    let session = SessionSummary {
        session_id: "ses_dh_1".to_owned(),
        workspace_id: "ws_dh".to_owned(),
        driver_id: "acp:codex".to_owned(),
        title: "Cursor Handover".to_owned(),
        status: SessionStatus::Idle,
        target: ExecutionTarget::Local {
            working_dir: "/repo-dh".to_owned(),
        },
        external_session_id: None,
        parent_session_id: None,
        harness_name: None,
        harness_role: None,
        workflow_run_id: None,
        workflow_stage_id: None,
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
        last_error: None,
        created_at_ms: 1_000,
        updated_at_ms: 1_000,
    };

    let messages = vec![
        ImportSessionMessageInput {
            turn_id: "t1".to_owned(),
            role: "user".to_owned(),
            content: "最初の質問です".to_owned(),
            seq_id: 1,
            created_at_ms: 1_001,
        },
        ImportSessionMessageInput {
            turn_id: "t1".to_owned(),
            role: "assistant".to_owned(),
            content: "最初の回答です。日本語マルチバイト境界テスト。".to_owned(),
            seq_id: 2,
            created_at_ms: 1_002,
        },
    ];

    let import_record = ImportedSessionRecord {
        import_id: "imp_dh_1".to_owned(),
        session_id: "ses_dh_1".to_owned(),
        workspace_id: "ws_dh".to_owned(),
        source_kind: ImportSourceKind::Cursor,
        source_session_key: "cursor:comp_1".to_owned(),
        source_file_sha256: "deadbeef".to_owned(),
        source_display_hint: "Cursor/User/state.vscdb".to_owned(),
        upstream_session_id: None,
        native_resume_supported: false,
        native_resume_driver_id: None,
        imported_turn_count: 1,
        imported_message_count: 2,
        imported_event_count: 0,
        imported_at_ms: 1_002,
    };

    storage
        .import_session_atomic(&ImportSessionAtomicInput {
            session,
            events: Vec::new(),
            messages,
            import_record,
            self_handover_upto_seq_id: Some(2),
            continuation_mode: ImportContinuationMode::DirectHandover,
            source_provider_hint: Some("cursor".to_owned()),
        })
        .await
        .expect("import direct handover session");

    // 1. 水位カーソル取得
    assert_eq!(
        storage
            .get_session_self_handover_upto_seq("ses_dh_1")
            .await
            .expect("get upto seq"),
        Some(2)
    );
    assert_eq!(
        storage
            .get_session_self_handover_upto_seq("ses_missing")
            .await
            .expect("get missing upto seq"),
        None
    );

    // 2. インポート後に新規ユーザー発話 (seq_id=3) が追加されても、max_seq_id=2 以下のみ抽出される
    storage
        .insert_session_message("ses_dh_1", "t2", "user", "後続の新規プロンプト", 3, 2_000)
        .await
        .expect("insert follow-up user message");

    let upto_2 = storage
        .list_session_messages_tail_up_to_seq("ses_dh_1", 2, 32 * 1024)
        .await
        .expect("list tail up to seq 2");
    assert_eq!(upto_2.len(), 2);
    assert_eq!(upto_2[0].seq_id, 1);
    assert_eq!(upto_2[1].seq_id, 2);

    // 3. UTF-8 境界切り詰め（1件目が上限超えでも安全に切り詰める）
    let utf8_small = storage
        .list_session_messages_tail_up_to_seq("ses_dh_1", 2, 24)
        .await
        .expect("list utf8 truncated tail");
    assert_eq!(utf8_small.len(), 1);
    assert_eq!(utf8_small[0].seq_id, 2);
    assert!(utf8_small[0].role.len() + utf8_small[0].content.len() <= 24);
    assert!(utf8_small[0].content.ends_with("テスト。"));

    // 4. クリアは初回のみ true、2回目は false
    assert!(
        storage
            .clear_session_self_handover("ses_dh_1", 3_000)
            .await
            .expect("clear first")
    );
    assert_eq!(
        storage
            .get_session_self_handover_upto_seq("ses_dh_1")
            .await
            .expect("get after clear"),
        None
    );
    assert!(
        !storage
            .clear_session_self_handover("ses_dh_1", 3_100)
            .await
            .expect("clear second")
    );
}
