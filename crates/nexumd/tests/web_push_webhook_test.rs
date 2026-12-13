//! M5-3 統合テスト: 自己完結 VAPID Web Push (RFC 8291/8292)・410/404 自動削除・
//! 安全ペイロード変換・補助 Webhook (Discord / Slack / ntfy)・SSRF 防御。

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Router, response::IntoResponse};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nexum_contracts::{
    AttentionItem, AttentionKind, AttentionOption, AttentionOptionTone, AttentionStatus, ErrorCode,
    PushSubscribeParams, PushTestParams, WebhookKind,
};
use nexum_core::id::unix_time_ms;
use nexum_core::secrets::{InMemorySecretStore, SecretStore, SecretStoreError};
use nexum_core::security::mask_webhook_url;
use nexum_storage::{SqliteStorage, UpsertPushSubscription, UpsertPushWebhook};
use nexumd::web_push::{
    PushDispatcher, PushError, PushNotificationPayload, PushService, VAPID_FALLBACK_KEY_FILE,
    VAPID_SECRET_STORE_KEY, VapidKeyPair, WebPushDeliveryOutcome, WebhookDeliveryOutcome,
    build_safe_push_payload, decrypt_aes128gcm, default_vapid_subject,
    encrypt_aes128gcm_with_ephemeral, verify_vapid_authorization_header, webhook_secret_ref,
};
use p256::SecretKey;
use p256::elliptic_curve::sec1::ToSec1Point;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
struct CapturedRequest {
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
struct MockServerState {
    requests: Mutex<Vec<CapturedRequest>>,
}

impl MockServerState {
    fn record(&self, path: &str, headers: &HeaderMap, body: &Bytes) {
        let hdrs = headers
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
            .collect();
        self.requests.lock().unwrap().push(CapturedRequest {
            path: path.to_owned(),
            headers: hdrs,
            body: body.to_vec(),
        });
    }

    fn take_all(&self) -> Vec<CapturedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

async fn start_mock_server() -> (String, Arc<MockServerState>) {
    let state = Arc::new(MockServerState::default());

    let app = Router::new()
        .route(
            "/push/ok",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/push/ok", &headers, &body);
                    StatusCode::CREATED
                },
            ),
        )
        .route(
            "/push/gone",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/push/gone", &headers, &body);
                    StatusCode::GONE
                },
            ),
        )
        .route(
            "/push/not-found",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/push/not-found", &headers, &body);
                    StatusCode::NOT_FOUND
                },
            ),
        )
        .route(
            "/push/error",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/push/error", &headers, &body);
                    StatusCode::INTERNAL_SERVER_ERROR
                },
            ),
        )
        .route(
            "/push/slow",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/push/slow", &headers, &body);
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/webhook/discord",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/webhook/discord", &headers, &body);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/webhook/slack",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/webhook/slack", &headers, &body);
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/webhook/ntfy",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/webhook/ntfy", &headers, &body);
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/webhook/fail500",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/webhook/fail500", &headers, &body);
                    StatusCode::INTERNAL_SERVER_ERROR
                },
            ),
        )
        .route(
            "/webhook/slow",
            post(
                |State(st): State<Arc<MockServerState>>, headers: HeaderMap, body: Bytes| async move {
                    st.record("/webhook/slow", &headers, &body);
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/push/redirect",
            post(|| async move {
                (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "http://127.0.0.1:9/internal")],
                )
                    .into_response()
            }),
        )
        .with_state(Arc::clone(&state));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://127.0.0.1:{}", addr.port()), state)
}

fn generate_subscriber_keys() -> ([u8; 32], String, [u8; 16], String) {
    let mut priv_bytes = [0u8; 32];
    priv_bytes[31] = 7;
    priv_bytes[0] = 0x2a;
    let sk = SecretKey::from_slice(&priv_bytes).unwrap();
    let pub_sec1 = sk.public_key().to_sec1_point(false);
    let p256dh_b64url = URL_SAFE_NO_PAD.encode(pub_sec1.as_bytes());

    let auth = [0x11u8; 16];
    let auth_b64url = URL_SAFE_NO_PAD.encode(auth);
    (priv_bytes, p256dh_b64url, auth, auth_b64url)
}

fn sample_attention(
    attention_id: &str,
    kind: AttentionKind,
    title: &str,
    description: Option<&str>,
    payload_json: Option<&str>,
) -> AttentionItem {
    AttentionItem {
        attention_id: attention_id.to_owned(),
        workspace_id: "ws_test_01".to_owned(),
        session_id: "sess_test_01".to_owned(),
        turn_id: Some("turn_01".to_owned()),
        kind,
        status: AttentionStatus::Pending,
        title: title.to_owned(),
        description: description.map(str::to_owned),
        payload_json: payload_json.map(str::to_owned),
        options: vec![AttentionOption {
            option_id: "opt_1".to_owned(),
            label: "CANARY_OPTION_SECRET_888".to_owned(),
            description: Some("CANARY_OPTION_DESC_777".to_owned()),
            tone: AttentionOptionTone::ApproveOnce,
        }],
        blocked_downstream_count: 1,
        resolution_summary: None,
        created_at_ms: unix_time_ms(),
        resolved_at_ms: None,
    }
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn rfc8291_appendix_a_公式テストベクタと1バイト単位で完全一致し復号往復も成功する() {
    let plaintext = b"When I grow up, I want to be a watermelon";
    let ua_private = URL_SAFE_NO_PAD
        .decode("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94")
        .unwrap();
    let ua_public = URL_SAFE_NO_PAD
        .decode("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4")
        .unwrap();
    let as_private = URL_SAFE_NO_PAD
        .decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw")
        .unwrap();
    let auth_secret = URL_SAFE_NO_PAD.decode("BTBZMqHH6r4Tts7J_aSIgg").unwrap();
    let salt: [u8; 16] = URL_SAFE_NO_PAD
        .decode("DGv6ra1nlYgDCS1FRnbzlw")
        .unwrap()
        .try_into()
        .unwrap();

    let encrypted =
        encrypt_aes128gcm_with_ephemeral(plaintext, &ua_public, &auth_secret, &as_private, &salt)
            .expect("RFC 8291 encryption must succeed");

    let expected = URL_SAFE_NO_PAD
        .decode(
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
        )
        .unwrap();

    assert_eq!(encrypted.len(), 144);
    assert_eq!(encrypted, expected);

    let decrypted =
        decrypt_aes128gcm(&encrypted, &ua_private, &auth_secret).expect("decryption must succeed");
    assert_eq!(decrypted, plaintext);
}

#[tokio::test]
async fn vapid鍵ペア初回自動生成と再起動復元およびキーリング不可時のファイルフォールバックが動作する()
 {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("state.db");
    let storage = SqliteStorage::open(&db_path).await.unwrap();
    let secret_store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());

    let svc1 = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();
    let pub1 = svc1.public_key_b64url().to_owned();
    assert_eq!(pub1.len(), 87);

    // Debug 出力に秘密鍵が含まれないことを確認
    let debug_text = format!("{svc1:?}");
    assert!(debug_text.contains("[REDACTED]"));

    // 再起動を模擬して同一鍵ペアが復元されることを確認
    let svc2 = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();
    assert_eq!(svc2.public_key_b64url(), pub1);

    let meta = storage.get_vapid_meta().await.unwrap().unwrap();
    assert_eq!(meta.secret_storage_kind, "secret_store");
    assert_eq!(meta.public_key_b64url, pub1);

    // OS キーリング利用不可環境での 0o600 ファイルフォールバック検証
    let tmp_file = TempDir::new().unwrap();
    let storage_file = SqliteStorage::open(&tmp_file.path().join("state.db"))
        .await
        .unwrap();
    let unavailable = Arc::new(InMemorySecretStore::new());
    unavailable.set_unavailable(Some("headless environment".to_owned()));
    let unavailable_trait: Arc<dyn SecretStore> = unavailable;

    let svc_file_1 = PushService::initialize(
        storage_file.clone(),
        Arc::clone(&unavailable_trait),
        tmp_file.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();
    assert!(tmp_file.path().join(VAPID_FALLBACK_KEY_FILE).exists());
    let file_meta = storage_file.get_vapid_meta().await.unwrap().unwrap();
    assert_eq!(file_meta.secret_storage_kind, "file");

    let svc_file_2 = PushService::initialize(
        storage_file.clone(),
        Arc::clone(&unavailable_trait),
        tmp_file.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();
    assert_eq!(
        svc_file_2.public_key_b64url(),
        svc_file_1.public_key_b64url()
    );

    storage.close().await;
    storage_file.close().await;
}

#[tokio::test]
async fn ローカルモックへのweb_push暗号化送信でvapid署名検証とaes128gcm復号と機密除外が成立する() {
    let (base_url, mock) = start_mock_server().await;
    let tmp = TempDir::new().unwrap();
    let storage = SqliteStorage::open(&tmp.path().join("state.db"))
        .await
        .unwrap();
    let secret_store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());

    let service = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap()
    .with_allow_loopback_for_tests(true)
    .unwrap();

    let (ua_private, p256dh_b64url, auth_secret, auth_b64url) = generate_subscriber_keys();

    let sub = storage
        .upsert_push_subscription(&UpsertPushSubscription {
            subscription_id: "sub_ok_01".to_owned(),
            device_id: None,
            endpoint: format!("{base_url}/push/ok"),
            p256dh_b64url,
            auth_b64url,
            enabled_kinds: vec![
                AttentionKind::SecretInput,
                AttentionKind::ToolApproval,
                AttentionKind::ClarificationQuestion,
                AttentionKind::LeaseConflict,
                AttentionKind::StageOrBudgetGate,
            ],
            now_ms: unix_time_ms(),
        })
        .await
        .unwrap();

    // 補助 Webhook (Discord / Slack / ntfy) も同時登録
    for (id, kind, path, bearer) in [
        ("wh_discord", WebhookKind::Discord, "/webhook/discord", None),
        ("wh_slack", WebhookKind::Slack, "/webhook/slack", None),
        (
            "wh_ntfy",
            WebhookKind::Ntfy,
            "/webhook/ntfy",
            Some("ntfy-bearer-secret-42"),
        ),
    ] {
        let url = format!("{base_url}{path}");
        let sref = webhook_secret_ref(id);
        service.store_webhook_secret(&sref, &url, bearer).unwrap();
        storage
            .upsert_push_webhook(&UpsertPushWebhook {
                webhook_id: id.to_owned(),
                kind,
                name: format!("Test {id}"),
                masked_url: mask_webhook_url(&url),
                secret_ref: sref,
                enabled: true,
                enabled_kinds: vec![
                    AttentionKind::SecretInput,
                    AttentionKind::ToolApproval,
                    AttentionKind::ClarificationQuestion,
                ],
                now_ms: unix_time_ms(),
            })
            .await
            .unwrap();
    }

    let canary_secret = "CANARY_SECRET_TOKEN_999";
    let canary_sql = "DROP TABLE secret_tbl; -- sk-canary12345";

    // 1. SecretInput 配信（カナリア秘密が 1 バイトも含まれないこと）
    let secret_item = sample_attention(
        "att_secret_01",
        AttentionKind::SecretInput,
        &format!("APIキー入力: {canary_secret}"),
        Some(&format!("詳細: {canary_secret}")),
        Some(&format!(r#"{{"secret":"{canary_secret}"}}"#)),
    );
    let report1 = service.dispatch_attention(&secret_item).await;
    assert_eq!(report1.delivered, 4); // 1 Web Push + 3 Webhooks
    assert!(report1.failures.is_empty());

    let reqs1 = mock.take_all();
    assert_eq!(reqs1.len(), 4);

    // Web Push リクエストのヘッダ・VAPID ES256 P1363 署名・aes128gcm 復号を検証
    let push_req = reqs1.iter().find(|r| r.path == "/push/ok").unwrap();
    assert_eq!(push_req.header("content-encoding"), Some("aes128gcm"));
    assert_eq!(
        push_req.header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(push_req.header("ttl"), Some("86400"));
    assert_eq!(push_req.header("urgency"), Some("high"));

    let auth_hdr = push_req.header("authorization").unwrap();
    let claims = verify_vapid_authorization_header(
        auth_hdr,
        &base_url,
        service.public_key_b64url(),
        current_unix_secs(),
    )
    .expect("VAPID ES256 P1363 JWT signature must verify");
    assert_eq!(claims.sub, default_vapid_subject());

    let decrypted_bytes = decrypt_aes128gcm(&push_req.body, &ua_private, &auth_secret)
        .expect("aes128gcm payload must decrypt");
    let decrypted_str = String::from_utf8(decrypted_bytes).unwrap();
    assert!(!decrypted_str.contains(canary_secret));
    assert!(!decrypted_str.contains("CANARY_OPTION_SECRET_888"));
    let parsed_payload: PushNotificationPayload = serde_json::from_str(&decrypted_str).unwrap();
    assert_eq!(parsed_payload.kind, "secret_input");
    assert_eq!(parsed_payload.url, "/?view=triage&attention=att_secret_01");
    assert!(!parsed_payload.title.is_empty());
    assert!(!parsed_payload.body.is_empty());

    // Discord / Slack / ntfy Webhook 検証（カナリア除外 + ntfy Bearer ヘッダ）
    let discord_req = reqs1.iter().find(|r| r.path == "/webhook/discord").unwrap();
    let discord_body = String::from_utf8(discord_req.body.clone()).unwrap();
    assert!(!discord_body.contains(canary_secret));
    let discord_json: serde_json::Value = serde_json::from_str(&discord_body).unwrap();
    assert!(discord_json.get("content").is_some());
    assert!(discord_json.get("embeds").is_some());

    let slack_req = reqs1.iter().find(|r| r.path == "/webhook/slack").unwrap();
    let slack_body = String::from_utf8(slack_req.body.clone()).unwrap();
    assert!(!slack_body.contains(canary_secret));
    let slack_json: serde_json::Value = serde_json::from_str(&slack_body).unwrap();
    assert!(slack_json.get("text").is_some());

    let ntfy_req = reqs1.iter().find(|r| r.path == "/webhook/ntfy").unwrap();
    assert_eq!(
        ntfy_req.header("authorization"),
        Some("Bearer ntfy-bearer-secret-42")
    );
    assert_eq!(ntfy_req.header("priority"), Some("high"));
    assert!(ntfy_req.header("title").is_some());
    let ntfy_body = String::from_utf8(ntfy_req.body.clone()).unwrap();
    assert!(!ntfy_body.contains(canary_secret));

    // 2. ToolApproval 配信（生 SQL / コマンド引数 / sk-canary が 1 バイトも含まれないこと）
    let tool_item = sample_attention(
        "att_tool_01",
        AttentionKind::ToolApproval,
        &format!("危険なSQL実行: {canary_sql}"),
        Some(&format!("cmd: {canary_sql}")),
        Some(&format!(
            r#"{{"tool_name":"sql_query","sql":"{canary_sql}","token":"{canary_secret}"}}"#
        )),
    );
    let report2 = service.dispatch_attention(&tool_item).await;
    assert_eq!(report2.delivered, 4);
    let reqs2 = mock.take_all();
    let push_req2 = reqs2.iter().find(|r| r.path == "/push/ok").unwrap();
    let dec2 =
        String::from_utf8(decrypt_aes128gcm(&push_req2.body, &ua_private, &auth_secret).unwrap())
            .unwrap();
    assert!(!dec2.contains(canary_sql));
    assert!(!dec2.contains("DROP TABLE"));
    assert!(!dec2.contains("sk-canary"));
    assert!(!dec2.contains(canary_secret));
    assert!(dec2.contains("sql_query"));

    for wh_req in reqs2.iter().filter(|r| r.path.starts_with("/webhook/")) {
        let body = String::from_utf8(wh_req.body.clone()).unwrap();
        assert!(!body.contains(canary_sql));
        assert!(!body.contains("DROP TABLE"));
        assert!(!body.contains(canary_secret));
    }

    // 3. 全 5 種 AttentionKind の可視ペイロード生成網羅検証
    for (kind, expected_kind_str) in [
        (AttentionKind::SecretInput, "secret_input"),
        (AttentionKind::ToolApproval, "tool_approval"),
        (
            AttentionKind::ClarificationQuestion,
            "clarification_question",
        ),
        (AttentionKind::LeaseConflict, "lease_conflict"),
        (AttentionKind::StageOrBudgetGate, "stage_or_budget_gate"),
    ] {
        let item = sample_attention(
            "att_all_kinds",
            kind,
            "確認: Bearer secret-jwt-123 API_KEY=abcd1234 通常テキスト",
            Some("desc"),
            Some(r#"{"raw_payload":"NEVER_INCLUDE_THIS"}"#),
        );
        let p = build_safe_push_payload(&item);
        assert_eq!(p.kind, expected_kind_str);
        assert!(!p.title.is_empty());
        assert!(!p.body.is_empty());
        assert!(p.body.chars().count() <= 80);
        assert_eq!(p.url, "/?view=triage&attention=att_all_kinds");
        assert!(!p.body.contains("NEVER_INCLUDE_THIS"));
        assert!(!p.body.contains("secret-jwt-123"));
        assert!(!p.body.contains("abcd1234"));
    }

    // 配信成功が DB に記録されていること
    let updated_sub = storage
        .get_push_subscription(&sub.subscription_id)
        .await
        .unwrap()
        .unwrap();
    assert!(updated_sub.last_success_at_ms.is_some());
    assert_eq!(updated_sub.consecutive_failures, 0);

    storage.close().await;
}

#[tokio::test]
async fn gone_410とnot_found_404で購読が自動削除され500とタイムアウトでも非ブロックで継続する() {
    let (base_url, _mock) = start_mock_server().await;
    let tmp = TempDir::new().unwrap();
    let storage = SqliteStorage::open(&tmp.path().join("state.db"))
        .await
        .unwrap();
    let secret_store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());

    let service = Arc::new(
        PushService::initialize(
            storage.clone(),
            Arc::clone(&secret_store),
            tmp.path().to_path_buf(),
            default_vapid_subject(),
        )
        .await
        .unwrap()
        .with_allow_loopback_for_tests(true)
        .unwrap()
        .with_request_timeout(Duration::from_millis(200))
        .unwrap(),
    );

    let (_, p256dh, _, auth) = generate_subscriber_keys();
    for (id, path) in [
        ("sub_gone", "/push/gone"),
        ("sub_404", "/push/not-found"),
        ("sub_err500", "/push/error"),
        ("sub_slow", "/push/slow"),
        ("sub_ok", "/push/ok"),
    ] {
        storage
            .upsert_push_subscription(&UpsertPushSubscription {
                subscription_id: id.to_owned(),
                device_id: None,
                endpoint: format!("{base_url}{path}"),
                p256dh_b64url: p256dh.clone(),
                auth_b64url: auth.clone(),
                enabled_kinds: vec![AttentionKind::ClarificationQuestion],
                now_ms: unix_time_ms(),
            })
            .await
            .unwrap();
    }

    // 500 とタイムアウトを返す Webhook も登録し、エラー文に秘密 URL が含まれないことを検証
    let secret_wh_token = "SUPER_SECRET_WH_PATH_TOKEN_999";
    for (id, path) in [
        (
            "wh_500",
            format!("/webhook/fail500?token={secret_wh_token}"),
        ),
        ("wh_slow", format!("/webhook/slow?token={secret_wh_token}")),
    ] {
        let url = format!("{base_url}{path}");
        let sref = webhook_secret_ref(id);
        service.store_webhook_secret(&sref, &url, None).unwrap();
        storage
            .upsert_push_webhook(&UpsertPushWebhook {
                webhook_id: id.to_owned(),
                kind: WebhookKind::Slack,
                name: id.to_owned(),
                masked_url: mask_webhook_url(&url),
                secret_ref: sref,
                enabled: true,
                enabled_kinds: vec![AttentionKind::ClarificationQuestion],
                now_ms: unix_time_ms(),
            })
            .await
            .unwrap();
    }

    let item = sample_attention(
        "att_cleanup_01",
        AttentionKind::ClarificationQuestion,
        "ビルド確認をお願いします",
        None,
        None,
    );
    let report = service.dispatch_attention(&item).await;

    // 410 と 404 は自動削除され removed_gone_ids に含まれる
    assert_eq!(report.removed_gone_ids.len(), 2);
    assert!(report.removed_gone_ids.contains(&"sub_gone".to_owned()));
    assert!(report.removed_gone_ids.contains(&"sub_404".to_owned()));
    assert!(
        storage
            .get_push_subscription("sub_gone")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        storage
            .get_push_subscription("sub_404")
            .await
            .unwrap()
            .is_none()
    );

    // 500 やタイムアウトがあっても sub_ok への配信は成功し、他の購読は残存して失敗記録が残る
    assert_eq!(report.delivered, 1);
    assert_eq!(report.failures.len(), 4); // sub_err500, sub_slow, wh_500, wh_slow
    for failure in &report.failures {
        assert!(
            !failure.contains(secret_wh_token),
            "failure reason leaked webhook secret token: {failure}"
        );
    }

    let err_sub = storage
        .get_push_subscription("sub_err500")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(err_sub.consecutive_failures, 1);
    assert_eq!(
        err_sub.last_failure_reason.as_deref(),
        Some("http_status_500")
    );

    let slow_wh = storage.get_push_webhook("wh_slow").await.unwrap().unwrap();
    assert_eq!(
        slow_wh.record.last_error_redacted.as_deref(),
        Some("request_timeout")
    );

    // push.test API も正常動作することを確認
    let test_report = service
        .send_test_push(&PushTestParams {
            subscription_id: Some("sub_ok".to_owned()),
            webhook_id: None,
        })
        .await
        .unwrap();
    let test_res = test_report.into_push_test_result();
    assert_eq!(test_res.delivered, 1);
    assert_eq!(test_res.removed_gone, 0);

    // PushDispatcher の非ブロック投入・410 削除コールバック・グレースフル停止を検証
    storage
        .upsert_push_subscription(&UpsertPushSubscription {
            subscription_id: "sub_gone_bg".to_owned(),
            device_id: None,
            endpoint: format!("{base_url}/push/gone"),
            p256dh_b64url: p256dh,
            auth_b64url: auth,
            enabled_kinds: vec![AttentionKind::LeaseConflict],
            now_ms: unix_time_ms(),
        })
        .await
        .unwrap();

    let (removed_tx, mut removed_rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let dispatcher = PushDispatcher::spawn(
        Arc::clone(&service),
        cancel,
        Some(Arc::new(move |sub_id, reason| {
            let _ = removed_tx.send((sub_id, reason));
        })),
    );
    assert!(dispatcher.enqueue_attention(sample_attention(
        "att_bg_01",
        AttentionKind::LeaseConflict,
        "リース競合",
        None,
        None,
    )));

    let (removed_id, reason) = tokio::time::timeout(Duration::from_secs(3), removed_rx.recv())
        .await
        .expect("dispatcher must notify removed gone subscription")
        .unwrap();
    assert_eq!(removed_id, "sub_gone_bg");
    assert_eq!(reason, "subscription_gone");

    dispatcher.shutdown().await;
    storage.close().await;
}

#[tokio::test]
async fn 本番モードのssrfガードがループバックとプライベートipおよびリダイレクトを即時拒否する() {
    let (base_url, _mock) = start_mock_server().await;
    let tmp = TempDir::new().unwrap();
    let storage = SqliteStorage::open(&tmp.path().join("state.db"))
        .await
        .unwrap();
    let secret_store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());

    // 既定（本番モード: allow_loopback_for_tests = false）
    let prod_service = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();

    let (_, p256dh, _, auth) = generate_subscriber_keys();

    for (idx, blocked_url) in [
        format!("{base_url}/push/ok"),
        "http://127.0.0.1:8080/push".to_owned(),
        "https://127.0.0.1/push".to_owned(),
        "https://10.0.0.1/push".to_owned(),
        "https://192.168.1.10/push".to_owned(),
        "https://169.254.169.254/latest/meta-data".to_owned(),
        "https://localhost/push".to_owned(),
        "https://service.internal/push".to_owned(),
    ]
    .into_iter()
    .enumerate()
    {
        let params = PushSubscribeParams {
            endpoint: blocked_url.clone(),
            p256dh_b64url: p256dh.clone(),
            auth_b64url: auth.clone(),
            enabled_kinds: None,
        };
        assert!(
            matches!(
                prod_service.validate_subscription_params(&params),
                Err(PushError::SsrfBlocked(_))
            ),
            "expected SSRF block for {blocked_url}"
        );

        let sub = storage
            .upsert_push_subscription(&UpsertPushSubscription {
                subscription_id: format!("sub_ssrf_{idx}"),
                device_id: None,
                endpoint: blocked_url.clone(),
                p256dh_b64url: p256dh.clone(),
                auth_b64url: auth.clone(),
                enabled_kinds: vec![AttentionKind::ClarificationQuestion],
                now_ms: unix_time_ms(),
            })
            .await
            .unwrap();
        let outcome = prod_service
            .send_web_push(
                &sub,
                &build_safe_push_payload(&sample_attention(
                    "att_ssrf",
                    AttentionKind::ClarificationQuestion,
                    "test",
                    None,
                    None,
                )),
            )
            .await;
        assert!(
            matches!(outcome, WebPushDeliveryOutcome::Failed { ref reason, .. } if reason.starts_with("ssrf_blocked:")),
            "expected ssrf_blocked failure for {blocked_url}, got {outcome:?}"
        );

        // Webhook 側も本番モードで即時拒否されること
        assert!(
            matches!(
                prod_service.store_webhook_secret("push_wh_ssrf", &blocked_url, None),
                Err(PushError::SsrfBlocked(_))
            ),
            "expected webhook SSRF block for {blocked_url}"
        );
    }

    // リダイレクト型 SSRF 遮断（302 を追従せず失敗扱いになること）
    let test_service = prod_service.with_allow_loopback_for_tests(true).unwrap();
    let redir_sub = storage
        .upsert_push_subscription(&UpsertPushSubscription {
            subscription_id: "sub_redir".to_owned(),
            device_id: None,
            endpoint: format!("{base_url}/push/redirect"),
            p256dh_b64url: p256dh,
            auth_b64url: auth,
            enabled_kinds: vec![AttentionKind::ClarificationQuestion],
            now_ms: unix_time_ms(),
        })
        .await
        .unwrap();
    let redir_outcome = test_service
        .send_web_push(
            &redir_sub,
            &build_safe_push_payload(&sample_attention(
                "att_redir",
                AttentionKind::ClarificationQuestion,
                "test",
                None,
                None,
            )),
        )
        .await;
    assert!(matches!(
        redir_outcome,
        WebPushDeliveryOutcome::Failed { ref reason, .. } if reason == "http_status_302"
    ));

    // Webhook に本番モードで非 HTTPS / ループバックが既に保存されていた場合も送信時に遮断されること
    let sref = webhook_secret_ref("wh_ssrf_stored");
    test_service
        .store_webhook_secret(&sref, &format!("{base_url}/webhook/slack"), None)
        .unwrap();
    let wh = storage
        .upsert_push_webhook(&UpsertPushWebhook {
            webhook_id: "wh_ssrf_stored".to_owned(),
            kind: WebhookKind::Slack,
            name: "ssrf".to_owned(),
            masked_url: "http://127.0.0.1/***".to_owned(),
            secret_ref: sref,
            enabled: true,
            enabled_kinds: vec![AttentionKind::ClarificationQuestion],
            now_ms: unix_time_ms(),
        })
        .await
        .unwrap();
    let prod_again = test_service.with_allow_loopback_for_tests(false).unwrap();
    let wh_outcome = prod_again
        .send_webhook(
            &wh,
            &build_safe_push_payload(&sample_attention(
                "att_wh_ssrf",
                AttentionKind::ClarificationQuestion,
                "test",
                None,
                None,
            )),
        )
        .await;
    assert!(matches!(
        wh_outcome,
        WebhookDeliveryOutcome::Failed { ref reason, .. } if reason.starts_with("ssrf_blocked:")
    ));

    // VapidKeyPair 生成・復元チェック
    let kp = VapidKeyPair::generate().unwrap();
    assert_eq!(kp.public_key_b64url().len(), 87);

    storage.close().await;
}

#[tokio::test]
async fn vapid初期化が一時的backend_unavailable時に無断ローテーションせず鍵紛失時のみ再生成する() {
    let tmp = TempDir::new().unwrap();
    let storage = SqliteStorage::open(&tmp.path().join("state.db"))
        .await
        .unwrap();
    let mem_store = Arc::new(InMemorySecretStore::new());
    let secret_store: Arc<dyn SecretStore> = Arc::clone(&mem_store) as Arc<dyn SecretStore>;

    // 初回生成（secret_store 保存）
    let svc1 = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();
    let original_pub = svc1.public_key_b64url().to_owned();
    let original_meta = storage.get_vapid_meta().await.unwrap().unwrap();
    assert_eq!(original_meta.secret_storage_kind, "secret_store");

    // 1. 一時的 BackendUnavailable 発生時: 既存メタを上書きせずエラー返却し、フォールバックファイルも作らない
    mem_store.set_unavailable(Some("keyring temporarily locked".to_owned()));
    let err = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        PushError::SecretStore(SecretStoreError::BackendUnavailable(_))
    ));
    assert_eq!(err.error_code(), ErrorCode::SecretStoreUnavailable);
    assert!(!tmp.path().join(VAPID_FALLBACK_KEY_FILE).exists());
    let meta_after_unavail = storage.get_vapid_meta().await.unwrap().unwrap();
    assert_eq!(meta_after_unavail.public_key_b64url, original_pub);
    assert_eq!(meta_after_unavail.secret_storage_kind, "secret_store");

    // 復旧後は同一鍵で正常復元できる
    mem_store.set_unavailable(None);
    let svc_recovered = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();
    assert_eq!(svc_recovered.public_key_b64url(), original_pub);

    // 2. 異ストア間公開鍵照合: meta が "file" を指しているが一致鍵が secret_store に存在する場合、
    //    ローテーションせず復元し secret_storage_kind のみ同期する
    let mut mismatched_kind_meta = meta_after_unavail.clone();
    mismatched_kind_meta.secret_storage_kind = "file".to_owned();
    storage
        .upsert_vapid_meta(&mismatched_kind_meta)
        .await
        .unwrap();
    let svc_synced = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();
    assert_eq!(svc_synced.public_key_b64url(), original_pub);
    let synced_meta = storage.get_vapid_meta().await.unwrap().unwrap();
    assert_eq!(synced_meta.public_key_b64url, original_pub);
    assert_eq!(synced_meta.secret_storage_kind, "secret_store");

    // 3. SecretStore 正常稼働中で真の鍵紛失（Ok(None)）の場合のみ再生成し、残留ファイルも削除する
    assert!(
        secret_store
            .delete_provider_key(VAPID_SECRET_STORE_KEY)
            .unwrap()
    );
    let stale_file = tmp.path().join(VAPID_FALLBACK_KEY_FILE);
    std::fs::write(&stale_file, "stale-invalid-key").unwrap();
    assert!(stale_file.exists());

    let svc_regen = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();
    assert_ne!(svc_regen.public_key_b64url(), original_pub);
    let regen_meta = storage.get_vapid_meta().await.unwrap().unwrap();
    assert_eq!(regen_meta.public_key_b64url, svc_regen.public_key_b64url());
    assert_eq!(regen_meta.secret_storage_kind, "secret_store");
    assert!(!stale_file.exists());

    storage.close().await;
}

#[tokio::test]
async fn webhook_bearer_token検証とrfc8292_subject検証とdispatcher進行中中断が機能する() {
    let (base_url, _mock) = start_mock_server().await;
    let tmp = TempDir::new().unwrap();
    let storage = SqliteStorage::open(&tmp.path().join("state.db"))
        .await
        .unwrap();
    let secret_store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());

    // RFC 8292 不正 subject は初期化時に拒否される
    let bad_subj_err = PushService::initialize(
        storage.clone(),
        Arc::clone(&secret_store),
        tmp.path().to_path_buf(),
        "http://insecure.example.com",
    )
    .await
    .unwrap_err();
    assert!(matches!(bad_subj_err, PushError::InvalidInput(_)));
    assert_eq!(bad_subj_err.error_code(), ErrorCode::InvalidParams);

    let service = Arc::new(
        PushService::initialize(
            storage.clone(),
            Arc::clone(&secret_store),
            tmp.path().to_path_buf(),
            "https://example.com/push",
        )
        .await
        .unwrap()
        .with_allow_loopback_for_tests(true)
        .unwrap()
        .with_request_timeout(Duration::from_secs(5))
        .unwrap(),
    );

    // store_webhook_secret が CRLF・制御文字・非 ASCII の bearer_token を即時拒否すること
    let valid_wh_url = format!("{base_url}/webhook/ntfy");
    for bad_token in [
        "tok\r\nX-Injected: evil",
        "tok\nnewline",
        "tok\x00nul",
        "日本語トークン",
    ] {
        let err = service
            .store_webhook_secret(
                &webhook_secret_ref("wh_bad_bearer"),
                &valid_wh_url,
                Some(bad_token),
            )
            .unwrap_err();
        assert!(
            matches!(err, PushError::InvalidInput(_)),
            "expected InvalidInput for bearer token {bad_token:?}, got {err:?}"
        );
        assert_eq!(err.error_code(), ErrorCode::InvalidParams);
    }

    // PushDispatcher の進行中配信キャンセル中断テスト（/push/slow は 600ms 待機するが即座に中断終了する）
    let (_, p256dh, _, auth) = generate_subscriber_keys();
    storage
        .upsert_push_subscription(&UpsertPushSubscription {
            subscription_id: "sub_slow_cancel".to_owned(),
            device_id: None,
            endpoint: format!("{base_url}/push/slow"),
            p256dh_b64url: p256dh,
            auth_b64url: auth,
            enabled_kinds: vec![AttentionKind::ClarificationQuestion],
            now_ms: unix_time_ms(),
        })
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    let dispatcher = PushDispatcher::spawn(Arc::clone(&service), cancel, None);
    assert!(dispatcher.enqueue_attention(sample_attention(
        "att_slow_cancel",
        AttentionKind::ClarificationQuestion,
        "スロー配信キャンセル確認",
        None,
        None,
    )));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = std::time::Instant::now();
    dispatcher.shutdown().await;
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "shutdown should cancel in-flight dispatch quickly, elapsed={:?}",
        started.elapsed()
    );

    storage.close().await;
}

#[tokio::test]
async fn 異なるowner_daemon_idのvapid鍵が同一secret_store内で衝突せず既存dbレガシー移行も機能する()
{
    let shared_store = Arc::new(InMemorySecretStore::new());
    let secret_store: Arc<dyn SecretStore> = Arc::clone(&shared_store) as Arc<dyn SecretStore>;

    // 1. 先行レガシー鍵が同一 SecretStore に存在しても、新規 DB のスコープ付きデーモンは一切触れない
    let legacy_dir = TempDir::new().unwrap();
    let legacy_storage = SqliteStorage::open(&legacy_dir.path().join("state.db"))
        .await
        .unwrap();
    let legacy_svc = PushService::initialize(
        legacy_storage.clone(),
        Arc::clone(&secret_store),
        legacy_dir.path().to_path_buf(),
        default_vapid_subject(),
    )
    .await
    .unwrap();
    let legacy_pub = legacy_svc.public_key_b64url().to_owned();

    // 2. 異なる owner_daemon_id（異なる --data-dir 想定）の 2 台を同一 SecretStore で初期化
    let key_a = nexumd::web_push::vapid_secret_store_key_for_daemon("dmn_alpha_001");
    let key_b = nexumd::web_push::vapid_secret_store_key_for_daemon("dmn_beta_002");
    assert_ne!(key_a, key_b);
    assert_ne!(key_a, VAPID_SECRET_STORE_KEY);
    assert_ne!(key_b, VAPID_SECRET_STORE_KEY);
    assert!(nexum_core::secrets::validate_provider_id(&key_a).is_ok());
    assert!(nexum_core::secrets::validate_provider_id(&key_b).is_ok());

    let dir_a = TempDir::new().unwrap();
    let storage_a = SqliteStorage::open(&dir_a.path().join("state.db"))
        .await
        .unwrap();
    let svc_a = PushService::initialize_with_secret_key(
        storage_a.clone(),
        Arc::clone(&secret_store),
        dir_a.path().to_path_buf(),
        default_vapid_subject(),
        &key_a,
    )
    .await
    .unwrap();
    let pub_a = svc_a.public_key_b64url().to_owned();
    assert_ne!(pub_a, legacy_pub);

    let dir_b = TempDir::new().unwrap();
    let storage_b = SqliteStorage::open(&dir_b.path().join("state.db"))
        .await
        .unwrap();
    let svc_b = PushService::initialize_with_secret_key(
        storage_b.clone(),
        Arc::clone(&secret_store),
        dir_b.path().to_path_buf(),
        default_vapid_subject(),
        &key_b,
    )
    .await
    .unwrap();
    let pub_b = svc_b.public_key_b64url().to_owned();
    assert_ne!(pub_b, pub_a);
    assert_ne!(pub_b, legacy_pub);

    // 3. 再起動しても互いの鍵を破壊・上書きせず各自の元の公開鍵を復元できる
    let svc_a_restarted = PushService::initialize_with_secret_key(
        storage_a.clone(),
        Arc::clone(&secret_store),
        dir_a.path().to_path_buf(),
        default_vapid_subject(),
        &key_a,
    )
    .await
    .unwrap();
    assert_eq!(svc_a_restarted.public_key_b64url(), pub_a);

    let svc_b_restarted = PushService::initialize_with_secret_key(
        storage_b.clone(),
        Arc::clone(&secret_store),
        dir_b.path().to_path_buf(),
        default_vapid_subject(),
        &key_b,
    )
    .await
    .unwrap();
    assert_eq!(svc_b_restarted.public_key_b64url(), pub_b);

    // 4. 既存 DB（push_vapid_meta あり）をスコープ鍵付きで再起動すると、
    //    旧 VAPID_SECRET_STORE_KEY から後方互換復元し、スコープ鍵へ移行保存する
    let key_legacy_migrated =
        nexumd::web_push::vapid_secret_store_key_for_daemon("dmn_legacy_migrated");
    let legacy_migrated_svc = PushService::initialize_with_secret_key(
        legacy_storage.clone(),
        Arc::clone(&secret_store),
        legacy_dir.path().to_path_buf(),
        default_vapid_subject(),
        &key_legacy_migrated,
    )
    .await
    .unwrap();
    assert_eq!(legacy_migrated_svc.public_key_b64url(), legacy_pub);
    assert!(
        secret_store
            .get_provider_key(&key_legacy_migrated)
            .unwrap()
            .is_some(),
        "legacy VAPID key must be migrated into the daemon-scoped key"
    );

    // 旧レガシー鍵を削除しても、移行先スコープ鍵から同一公開鍵を復元できる
    assert!(
        secret_store
            .delete_provider_key(VAPID_SECRET_STORE_KEY)
            .unwrap()
    );
    let legacy_after_delete = PushService::initialize_with_secret_key(
        legacy_storage.clone(),
        Arc::clone(&secret_store),
        legacy_dir.path().to_path_buf(),
        default_vapid_subject(),
        &key_legacy_migrated,
    )
    .await
    .unwrap();
    assert_eq!(legacy_after_delete.public_key_b64url(), legacy_pub);

    legacy_storage.close().await;
    storage_a.close().await;
    storage_b.close().await;
}
