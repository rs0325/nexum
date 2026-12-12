#![forbid(unsafe_code)]
//! M5-2: 60 秒単回 QR ペアリング・Pure Rust WebAuthn Passkey RP 検証・リモートセッション管理の決定論的結合テスト。

use std::collections::BTreeMap;

use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, HOST, ORIGIN};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as CborValue;
use nexum_contracts::{
    AttentionKind, ErrorCode, WebAuthnLoginFinishRequest, WebAuthnRegisterFinishRequest,
};
use nexum_storage::{SqliteStorage, UpsertPushSubscription};
use nexumd::remote_auth::{
    CsrfPolicy, PAIRING_TOKEN_TTL_MS, RemoteAuthConfig, RemoteAuthError, RemoteAuthService,
    RemoteSessionRegistry, SESSION_COOKIE_NAME, build_clear_session_cookie, extract_session_cookie,
    has_proxy_forwarding_headers, revoke_device_full, validate_remote_csrf, validate_rp_origin,
};
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{DerSignature, SigningKey};
use sha2::{Digest, Sha256};

const RP_ORIGIN: &str = "https://nexum-box.tail1234.ts.net";
const RP_ID: &str = "nexum-box.tail1234.ts.net";

async fn open_test_storage() -> SqliteStorage {
    SqliteStorage::open_in_memory()
        .await
        .expect("in-memory SQLite storage should open")
}

fn deterministic_signing_key(seed: u8) -> SigningKey {
    let mut secret = [0u8; 32];
    secret[31] = seed.max(1);
    secret[0] = 0x11;
    SigningKey::from_bytes((&secret).into()).expect("valid deterministic P-256 key")
}

fn encode_cbor(value: &CborValue) -> Vec<u8> {
    let mut buf = Vec::new();
    ciborium::into_writer(value, &mut buf).expect("CBOR serialization should succeed");
    buf
}

fn build_p256_cose_key(signing_key: &SigningKey) -> Vec<u8> {
    let verifying_key = signing_key.verifying_key();
    let encoded_point = verifying_key.to_sec1_point(false);
    let x = encoded_point.x().expect("uncompressed x").to_vec();
    let y = encoded_point.y().expect("uncompressed y").to_vec();

    let map = CborValue::Map(vec![
        (CborValue::Integer(1.into()), CborValue::Integer(2.into())),
        (
            CborValue::Integer(3.into()),
            CborValue::Integer((-7).into()),
        ),
        (
            CborValue::Integer((-1).into()),
            CborValue::Integer(1.into()),
        ),
        (CborValue::Integer((-2).into()), CborValue::Bytes(x)),
        (CborValue::Integer((-3).into()), CborValue::Bytes(y)),
    ]);
    encode_cbor(&map)
}

fn build_registration_auth_data(
    rp_id: &str,
    flags: u8,
    sign_count: u32,
    credential_id: &[u8],
    cose_key_bytes: &[u8],
) -> Vec<u8> {
    let mut auth_data = Vec::new();
    auth_data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
    auth_data.push(flags);
    auth_data.extend_from_slice(&sign_count.to_be_bytes());
    // 16-byte AAGUID
    auth_data.extend_from_slice(&[
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
        0x10,
    ]);
    let cred_len = u16::try_from(credential_id.len()).expect("cred_id fits u16");
    auth_data.extend_from_slice(&cred_len.to_be_bytes());
    auth_data.extend_from_slice(credential_id);
    auth_data.extend_from_slice(cose_key_bytes);
    auth_data
}

fn build_attestation_object(auth_data: Vec<u8>) -> Vec<u8> {
    let map = CborValue::Map(vec![
        (
            CborValue::Text("fmt".to_owned()),
            CborValue::Text("none".to_owned()),
        ),
        (
            CborValue::Text("attStmt".to_owned()),
            CborValue::Map(Vec::new()),
        ),
        (
            CborValue::Text("authData".to_owned()),
            CborValue::Bytes(auth_data),
        ),
    ]);
    encode_cbor(&map)
}

fn build_client_data_json(
    ceremony_type: &str,
    challenge: &str,
    origin: &str,
    cross_origin: Option<bool>,
) -> Vec<u8> {
    let mut obj = BTreeMap::new();
    obj.insert("type", serde_json::json!(ceremony_type));
    obj.insert("challenge", serde_json::json!(challenge));
    obj.insert("origin", serde_json::json!(origin));
    if let Some(co) = cross_origin {
        obj.insert("crossOrigin", serde_json::json!(co));
    }
    serde_json::to_vec(&obj).expect("clientDataJSON should serialize")
}

fn build_assertion_auth_data(rp_id: &str, flags: u8, sign_count: u32) -> Vec<u8> {
    let mut auth_data = Vec::with_capacity(37);
    auth_data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
    auth_data.push(flags);
    auth_data.extend_from_slice(&sign_count.to_be_bytes());
    auth_data
}

fn sign_assertion(signing_key: &SigningKey, auth_data: &[u8], client_data_bytes: &[u8]) -> Vec<u8> {
    let client_data_hash = Sha256::digest(client_data_bytes);
    let mut signed_data = Vec::with_capacity(auth_data.len() + 32);
    signed_data.extend_from_slice(auth_data);
    signed_data.extend_from_slice(&client_data_hash);
    let sig: DerSignature = signing_key.sign(&signed_data);
    sig.as_bytes().to_vec()
}

fn extract_pair_token_from_url(url: &str) -> String {
    url.split_once("/#pair=")
        .expect("pairing URL should contain /#pair=")
        .1
        .to_owned()
}

fn cookie_header_to_request_headers(set_cookie: &str) -> HeaderMap {
    let cookie_pair = set_cookie
        .split(';')
        .next()
        .expect("Set-Cookie should have name=value");
    let mut headers = HeaderMap::new();
    headers.insert(
        COOKIE,
        HeaderValue::from_str(cookie_pair).expect("valid Cookie header"),
    );
    headers
}

async fn register_test_passkey(
    service: &RemoteAuthService,
    storage: &SqliteStorage,
    signing_key: &SigningKey,
    credential_id: &[u8],
    device_name: &str,
    now_ms: u64,
) -> (nexumd::remote_auth::RegistrationCompletion, String) {
    let pairing = service
        .start_pairing(storage, RP_ORIGIN, Some(device_name.to_owned()), now_ms)
        .await
        .expect("start_pairing should succeed");
    let token = extract_pair_token_from_url(&pairing.pairing_url);
    let redeemed = service
        .redeem_pairing(storage, &token, now_ms + 1_000, "client-1")
        .await
        .expect("redeem_pairing should succeed");
    let reg_start = service
        .start_registration(
            storage,
            &redeemed.registration_ticket,
            device_name,
            now_ms + 2_000,
        )
        .await
        .expect("start_registration should succeed");

    let challenge = reg_start.public_key["challenge"]
        .as_str()
        .expect("challenge string")
        .to_owned();
    let cose_key = build_p256_cose_key(signing_key);
    let auth_data =
        build_registration_auth_data(RP_ID, 0x01 | 0x04 | 0x40, 0, credential_id, &cose_key);
    let att_obj = build_attestation_object(auth_data);
    let client_data = build_client_data_json("webauthn.create", &challenge, RP_ORIGIN, Some(false));
    let cred_id_b64 = URL_SAFE_NO_PAD.encode(credential_id);

    let finish_req = WebAuthnRegisterFinishRequest {
        challenge_id: reg_start.challenge_id,
        device_name: device_name.to_owned(),
        credential: serde_json::json!({
            "id": cred_id_b64,
            "rawId": cred_id_b64,
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
                "transports": ["internal", "hybrid"],
            }
        }),
    };

    let completion = service
        .finish_registration(storage, &finish_req, now_ms + 3_000)
        .await
        .expect("finish_registration should succeed");
    (completion, cred_id_b64)
}

#[tokio::test]
async fn pairing_generate_redeem_single_use_expiry_and_rate_limit() {
    let storage = open_test_storage().await;
    let service = RemoteAuthService::new(RemoteAuthConfig {
        rate_limit_max_attempts: 3,
        rate_limit_window_ms: 60_000,
        ..RemoteAuthConfig::default()
    });

    // rp_origin 厳密検証
    let normalized = validate_rp_origin("https://My-Host.TailNet.ts.net:8443").expect("valid");
    assert_eq!(normalized.rp_id, "my-host.tailnet.ts.net");
    assert_eq!(normalized.origin, "https://my-host.tailnet.ts.net:8443");

    for invalid in [
        "http://nexum-box.tail1234.ts.net",
        "https://127.0.0.1:8443",
        "https://[::1]:8443",
        "https://user:pass@nexum-box.tail1234.ts.net",
        "https://nexum-box.tail1234.ts.net/path",
        "https://nexum-box.tail1234.ts.net/",
        "https://nexum-box.tail1234.ts.net?foo=1",
        "https://nexum-box.tail1234.ts.net#frag",
    ] {
        assert!(
            matches!(
                validate_rp_origin(invalid),
                Err(RemoteAuthError::InvalidRpOrigin(_))
            ),
            "should reject invalid rp_origin: {invalid}"
        );
    }

    // 1. ペアリング生成（#pair= フラグメント + SVG）
    let now = 1_700_000_000_000u64;
    let pairing = service
        .start_pairing(&storage, RP_ORIGIN, Some("My Phone".to_owned()), now)
        .await
        .expect("start_pairing should succeed");
    assert_eq!(pairing.ttl_secs, 60);
    assert_eq!(pairing.expires_at_ms, now + PAIRING_TOKEN_TTL_MS);
    assert!(
        pairing
            .pairing_url
            .starts_with(&format!("{RP_ORIGIN}/#pair="))
    );
    assert!(pairing.qr_svg.contains("<svg"));
    assert!(pairing.qr_svg.contains("</svg>"));

    let token = extract_pair_token_from_url(&pairing.pairing_url);
    assert!(token.len() >= 43);

    // 2. 60 秒以内引換成功
    let redeemed = service
        .redeem_pairing(&storage, &token, now + 30_000, "ip-1")
        .await
        .expect("first redeem should succeed");
    assert_eq!(redeemed.pairing_id, pairing.pairing_id);
    assert_eq!(redeemed.device_label_hint.as_deref(), Some("My Phone"));
    assert_eq!(redeemed.ticket_expires_at_ms, now + 30_000 + 120_000);

    // 3. 2 回目再利用拒否 (PairingExpiredOrInvalid)
    let replay_err = service
        .redeem_pairing(&storage, &token, now + 31_000, "ip-1")
        .await
        .expect_err("second redeem must fail");
    assert_eq!(replay_err.error_code(), ErrorCode::PairingExpiredOrInvalid);

    // 4. 60 秒超過期限切れ拒否
    let pairing2 = service
        .start_pairing(&storage, RP_ORIGIN, None, now)
        .await
        .expect("second start_pairing should succeed");
    let token2 = extract_pair_token_from_url(&pairing2.pairing_url);
    let expired_err = service
        .redeem_pairing(&storage, &token2, now + 60_000, "ip-1")
        .await
        .expect_err("expired pairing token must fail");
    assert_eq!(expired_err.error_code(), ErrorCode::PairingExpiredOrInvalid);

    // 5. レート制限超過（ip-1 は既に 3 回試行済み）
    let limited_err = service
        .redeem_pairing(&storage, "nonexistent", now + 61_000, "ip-1")
        .await
        .expect_err("rate limit must trigger on 4th attempt within window");
    assert!(matches!(limited_err, RemoteAuthError::RateLimited { .. }));
    assert_eq!(limited_err.http_status(), StatusCode::TOO_MANY_REQUESTS);

    // ウィンドウ経過後は再び受付可能（トークン不正エラーに戻る）
    let after_window = service
        .redeem_pairing(&storage, "nonexistent", now + 130_000, "ip-1")
        .await
        .expect_err("invalid token after rate limit window");
    assert!(matches!(
        after_window,
        RemoteAuthError::PairingExpiredOrInvalid(_)
    ));
}

#[tokio::test]
async fn webauthn_registration_ticket_cookie_and_single_use() {
    let storage = open_test_storage().await;
    let service = RemoteAuthService::default();
    let now = 1_700_000_100_000u64;

    let pairing = service
        .start_pairing(&storage, RP_ORIGIN, Some("Pixel".to_owned()), now)
        .await
        .expect("start_pairing");
    let token = extract_pair_token_from_url(&pairing.pairing_url);
    let redeemed = service
        .redeem_pairing(&storage, &token, now + 1_000, "client-a")
        .await
        .expect("redeem_pairing");

    // 登録開始
    let reg_start = service
        .start_registration(
            &storage,
            &redeemed.registration_ticket,
            "Pixel 9",
            now + 2_000,
        )
        .await
        .expect("start_registration");
    assert_eq!(reg_start.public_key["rp"]["id"], RP_ID);
    assert_eq!(reg_start.public_key["pubKeyCredParams"][0]["alg"], -7);
    assert_eq!(
        reg_start.public_key["authenticatorSelection"]["residentKey"],
        "required"
    );
    assert_eq!(
        reg_start.public_key["authenticatorSelection"]["userVerification"],
        "required"
    );
    assert_eq!(reg_start.public_key["attestation"], "none");

    // 同一登録チケットの 2 回目使用は拒否
    let ticket_replay = service
        .start_registration(
            &storage,
            &redeemed.registration_ticket,
            "Pixel 9",
            now + 2_500,
        )
        .await
        .expect_err("registration ticket must be single-use");
    assert_eq!(
        ticket_replay.error_code(),
        ErrorCode::PairingExpiredOrInvalid
    );

    // 本物の P-256 鍵ペアで登録完了
    let signing_key = deterministic_signing_key(7);
    let cred_id = b"cred-pixel-001";
    let challenge = reg_start.public_key["challenge"].as_str().unwrap();
    let cose_key = build_p256_cose_key(&signing_key);
    let auth_data = build_registration_auth_data(RP_ID, 0x01 | 0x04 | 0x40, 0, cred_id, &cose_key);
    let att_obj = build_attestation_object(auth_data);
    let client_data = build_client_data_json("webauthn.create", challenge, RP_ORIGIN, Some(false));
    let cred_id_b64 = URL_SAFE_NO_PAD.encode(cred_id);

    let finish_req = WebAuthnRegisterFinishRequest {
        challenge_id: reg_start.challenge_id,
        device_name: "Pixel 9".to_owned(),
        credential: serde_json::json!({
            "id": cred_id_b64,
            "rawId": cred_id_b64,
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
                "transports": ["internal"],
            }
        }),
    };

    let completion = service
        .finish_registration(&storage, &finish_req, now + 3_000)
        .await
        .expect("finish_registration should succeed");
    assert_eq!(completion.device.device_name, "Pixel 9");
    assert_eq!(completion.device.rp_id, RP_ID);
    assert_eq!(completion.device.active_session_count, 1);

    // __Host-nexum_session Cookie 属性検証
    let cookie = &completion.session_cookie_header;
    assert!(cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=")));
    assert!(cookie.contains("; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=604800"));

    // Cookie 抽出・DB セッション検証
    let req_headers = cookie_header_to_request_headers(cookie);
    assert!(extract_session_cookie(&req_headers).is_some());
    let validated = service
        .validate_session_from_headers(&storage, &req_headers, now + 4_000)
        .await
        .expect("validate_session_from_headers")
        .expect("session should be valid");
    assert_eq!(validated.remote_session_id, completion.remote_session_id);
    assert_eq!(validated.device_id, completion.device.device_id);

    // 同一登録 Challenge のリプレイ拒否
    let replay = service
        .finish_registration(&storage, &finish_req, now + 4_000)
        .await
        .expect_err("registration challenge replay must fail");
    assert_eq!(replay.error_code(), ErrorCode::WebauthnVerificationFailed);
}

#[tokio::test]
async fn webauthn_login_assertion_and_challenge_replay_rejection() {
    let storage = open_test_storage().await;
    let service = RemoteAuthService::default();
    let now = 1_700_000_200_000u64;

    // 登録前は start_login 拒否
    let no_creds = service
        .start_login(&storage, RP_ORIGIN, now)
        .await
        .expect_err("start_login must fail when no active passkeys exist");
    assert!(matches!(no_creds, RemoteAuthError::NoRegisteredPasskeys));

    let signing_key = deterministic_signing_key(11);
    let (reg, cred_id_b64) = register_test_passkey(
        &service,
        &storage,
        &signing_key,
        b"cred-login-001",
        "iPhone",
        now,
    )
    .await;

    // ログイン開始 (allowCredentials 確認)
    let login_start = service
        .start_login(&storage, RP_ORIGIN, now + 10_000)
        .await
        .expect("start_login should succeed");
    assert_eq!(login_start.public_key["rpId"], RP_ID);
    assert_eq!(login_start.public_key["userVerification"], "required");
    assert_eq!(
        login_start.public_key["allowCredentials"][0]["id"],
        cred_id_b64
    );

    let challenge = login_start.public_key["challenge"].as_str().unwrap();
    let client_data = build_client_data_json("webauthn.get", challenge, RP_ORIGIN, Some(false));
    let auth_data = build_assertion_auth_data(RP_ID, 0x01 | 0x04, 1);
    let sig_der = sign_assertion(&signing_key, &auth_data, &client_data);

    let login_req = WebAuthnLoginFinishRequest {
        challenge_id: login_start.challenge_id,
        credential: serde_json::json!({
            "id": cred_id_b64,
            "rawId": cred_id_b64,
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                "signature": URL_SAFE_NO_PAD.encode(&sig_der),
            }
        }),
    };

    let login_done = service
        .finish_login(&storage, &login_req, now + 11_000)
        .await
        .expect("finish_login should succeed");
    assert_eq!(login_done.device.device_id, reg.device.device_id);
    assert_eq!(login_done.device.active_session_count, 2);
    assert!(
        login_done
            .session_cookie_header
            .starts_with(&format!("{SESSION_COOKIE_NAME}="))
    );

    // Challenge リプレイ拒否
    let replay_err = service
        .finish_login(&storage, &login_req, now + 12_000)
        .await
        .expect_err("login challenge replay must fail");
    assert_eq!(
        replay_err.error_code(),
        ErrorCode::WebauthnVerificationFailed
    );
}

#[tokio::test]
async fn webauthn_negative_security_checks() {
    let storage = open_test_storage().await;
    let service = RemoteAuthService::default();
    let now = 1_700_000_300_000u64;
    let signing_key = deterministic_signing_key(21);
    let wrong_key = deterministic_signing_key(22);

    let (_reg, cred_id_b64) = register_test_passkey(
        &service,
        &storage,
        &signing_key,
        b"cred-sec-001",
        "SecDevice",
        now,
    )
    .await;

    // 1. ログイン時の Origin 改ざん拒否
    {
        let start = service
            .start_login(&storage, RP_ORIGIN, now + 10_000)
            .await
            .unwrap();
        let ch = start.public_key["challenge"].as_str().unwrap();
        let client_data =
            build_client_data_json("webauthn.get", ch, "https://evil.example.com", None);
        let auth_data = build_assertion_auth_data(RP_ID, 0x01 | 0x04, 1);
        let sig_der = sign_assertion(&signing_key, &auth_data, &client_data);
        let req = WebAuthnLoginFinishRequest {
            challenge_id: start.challenge_id,
            credential: serde_json::json!({
                "id": cred_id_b64,
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                    "signature": URL_SAFE_NO_PAD.encode(&sig_der),
                }
            }),
        };
        let err = service
            .finish_login(&storage, &req, now + 10_500)
            .await
            .unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::WebauthnVerificationFailed);
    }

    // 2. rpIdHash 不一致拒否
    {
        let start = service
            .start_login(&storage, RP_ORIGIN, now + 11_000)
            .await
            .unwrap();
        let ch = start.public_key["challenge"].as_str().unwrap();
        let client_data = build_client_data_json("webauthn.get", ch, RP_ORIGIN, None);
        let auth_data = build_assertion_auth_data("wrong.tail1234.ts.net", 0x01 | 0x04, 1);
        let sig_der = sign_assertion(&signing_key, &auth_data, &client_data);
        let req = WebAuthnLoginFinishRequest {
            challenge_id: start.challenge_id,
            credential: serde_json::json!({
                "id": cred_id_b64,
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                    "signature": URL_SAFE_NO_PAD.encode(&sig_der),
                }
            }),
        };
        let err = service
            .finish_login(&storage, &req, now + 11_500)
            .await
            .unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::WebauthnVerificationFailed);
    }

    // 3. UV=0 拒否
    {
        let start = service
            .start_login(&storage, RP_ORIGIN, now + 12_000)
            .await
            .unwrap();
        let ch = start.public_key["challenge"].as_str().unwrap();
        let client_data = build_client_data_json("webauthn.get", ch, RP_ORIGIN, None);
        let auth_data = build_assertion_auth_data(RP_ID, 0x01, 1); // UP only, UV=0
        let sig_der = sign_assertion(&signing_key, &auth_data, &client_data);
        let req = WebAuthnLoginFinishRequest {
            challenge_id: start.challenge_id,
            credential: serde_json::json!({
                "id": cred_id_b64,
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                    "signature": URL_SAFE_NO_PAD.encode(&sig_der),
                }
            }),
        };
        let err = service
            .finish_login(&storage, &req, now + 12_500)
            .await
            .unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::WebauthnVerificationFailed);
    }

    // 4. 不正署名（別鍵による署名）拒否
    {
        let start = service
            .start_login(&storage, RP_ORIGIN, now + 13_000)
            .await
            .unwrap();
        let ch = start.public_key["challenge"].as_str().unwrap();
        let client_data = build_client_data_json("webauthn.get", ch, RP_ORIGIN, None);
        let auth_data = build_assertion_auth_data(RP_ID, 0x01 | 0x04, 1);
        let sig_der = sign_assertion(&wrong_key, &auth_data, &client_data);
        let req = WebAuthnLoginFinishRequest {
            challenge_id: start.challenge_id,
            credential: serde_json::json!({
                "id": cred_id_b64,
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                    "signature": URL_SAFE_NO_PAD.encode(&sig_der),
                }
            }),
        };
        let err = service
            .finish_login(&storage, &req, now + 13_500)
            .await
            .unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::WebauthnVerificationFailed);
    }

    // 5. 登録時の不正 COSE 鍵（P-256 曲線外の座標）拒否
    {
        let pairing = service
            .start_pairing(&storage, RP_ORIGIN, None, now + 14_000)
            .await
            .unwrap();
        let tok = extract_pair_token_from_url(&pairing.pairing_url);
        let red = service
            .redeem_pairing(&storage, &tok, now + 14_100, "c-bad-cose")
            .await
            .unwrap();
        let start = service
            .start_registration(&storage, &red.registration_ticket, "BadCose", now + 14_200)
            .await
            .unwrap();
        let ch = start.public_key["challenge"].as_str().unwrap();

        // P-256 曲線上に乗らない座標 (x = [1; 32], y = [2; 32])
        let bad_cose = encode_cbor(&CborValue::Map(vec![
            (CborValue::Integer(1.into()), CborValue::Integer(2.into())),
            (
                CborValue::Integer(3.into()),
                CborValue::Integer((-7).into()),
            ),
            (
                CborValue::Integer((-1).into()),
                CborValue::Integer(1.into()),
            ),
            (
                CborValue::Integer((-2).into()),
                CborValue::Bytes(vec![1u8; 32]),
            ),
            (
                CborValue::Integer((-3).into()),
                CborValue::Bytes(vec![2u8; 32]),
            ),
        ]));
        let cid = b"cred-bad-cose";
        let auth_data = build_registration_auth_data(RP_ID, 0x01 | 0x04 | 0x40, 0, cid, &bad_cose);
        let att_obj = build_attestation_object(auth_data);
        let client_data = build_client_data_json("webauthn.create", ch, RP_ORIGIN, None);
        let cid_b64 = URL_SAFE_NO_PAD.encode(cid);
        let req = WebAuthnRegisterFinishRequest {
            challenge_id: start.challenge_id,
            device_name: "BadCose".to_owned(),
            credential: serde_json::json!({
                "id": cid_b64,
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
                }
            }),
        };
        let err = service
            .finish_registration(&storage, &req, now + 14_300)
            .await
            .unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::WebauthnVerificationFailed);
    }

    // 6. 登録時の CBOR 16 KiB 超過拒否
    {
        let pairing = service
            .start_pairing(&storage, RP_ORIGIN, None, now + 15_000)
            .await
            .unwrap();
        let tok = extract_pair_token_from_url(&pairing.pairing_url);
        let red = service
            .redeem_pairing(&storage, &tok, now + 15_100, "c-big-cbor")
            .await
            .unwrap();
        let start = service
            .start_registration(&storage, &red.registration_ticket, "BigCbor", now + 15_200)
            .await
            .unwrap();
        let ch = start.public_key["challenge"].as_str().unwrap();
        let client_data = build_client_data_json("webauthn.create", ch, RP_ORIGIN, None);
        let oversized_att = vec![0xaa; 16 * 1024 + 1];
        let req = WebAuthnRegisterFinishRequest {
            challenge_id: start.challenge_id,
            device_name: "BigCbor".to_owned(),
            credential: serde_json::json!({
                "id": "Y3JlZC1iaWc",
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&oversized_att),
                }
            }),
        };
        let err = service
            .finish_registration(&storage, &req, now + 15_300)
            .await
            .unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::WebauthnVerificationFailed);
    }
}

#[tokio::test]
async fn sign_count_monotonic_increase_zero_allowed_and_clone_detected() {
    let storage = open_test_storage().await;
    let service = RemoteAuthService::default();
    let now = 1_700_000_400_000u64;
    let signing_key = deterministic_signing_key(33);

    let (reg, cred_id_b64) = register_test_passkey(
        &service,
        &storage,
        &signing_key,
        b"cred-counter-001",
        "CounterDevice",
        now,
    )
    .await;

    let attempt_login = |sign_count: u32, ts: u64| {
        let storage = storage.clone();
        let service = service.clone();
        let signing_key = signing_key.clone();
        let cred_id_b64 = cred_id_b64.clone();
        async move {
            let start = service.start_login(&storage, RP_ORIGIN, ts).await.unwrap();
            let ch = start.public_key["challenge"].as_str().unwrap();
            let client_data = build_client_data_json("webauthn.get", ch, RP_ORIGIN, None);
            let auth_data = build_assertion_auth_data(RP_ID, 0x01 | 0x04, sign_count);
            let sig_der = sign_assertion(&signing_key, &auth_data, &client_data);
            let req = WebAuthnLoginFinishRequest {
                challenge_id: start.challenge_id,
                credential: serde_json::json!({
                    "id": cred_id_b64,
                    "type": "public-key",
                    "response": {
                        "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                        "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                        "signature": URL_SAFE_NO_PAD.encode(&sig_der),
                    }
                }),
            };
            service.finish_login(&storage, &req, ts + 100).await
        }
    };

    // 0 -> 0 は許容（同期型 Passkey）
    let ok0 = attempt_login(0, now + 10_000)
        .await
        .expect("0 -> 0 must be allowed");
    assert_eq!(ok0.device.active_session_count, 2);

    // 0 -> 5 は成功
    let ok5 = attempt_login(5, now + 20_000)
        .await
        .expect("0 -> 5 must succeed");
    assert_eq!(ok5.device.active_session_count, 3);

    // 5 -> 4 巻き戻しは PasskeyCloneDetected で拒否 & セッション未発行
    let rollback = attempt_login(4, now + 30_000)
        .await
        .expect_err("5 -> 4 rollback must trigger PasskeyCloneDetected");
    assert_eq!(rollback.error_code(), ErrorCode::PasskeyCloneDetected);
    assert!(matches!(
        rollback,
        RemoteAuthError::PasskeyCloneDetected {
            stored: 5,
            received: 4
        }
    ));

    // 5 -> 5 重複も PasskeyCloneDetected で拒否 & セッション未発行
    let duplicate = attempt_login(5, now + 40_000)
        .await
        .expect_err("5 -> 5 duplicate must trigger PasskeyCloneDetected");
    assert_eq!(duplicate.error_code(), ErrorCode::PasskeyCloneDetected);
    assert!(matches!(
        duplicate,
        RemoteAuthError::PasskeyCloneDetected {
            stored: 5,
            received: 5
        }
    ));

    // クローン拒否時にセッション数が増えていないことを検証
    let devices = storage.list_passkey_devices(now + 45_000).await.unwrap();
    let dev = devices
        .iter()
        .find(|d| d.device_id == reg.device.device_id)
        .unwrap();
    assert_eq!(dev.active_session_count, 3);

    // 5 -> 6 は成功
    let ok6 = attempt_login(6, now + 50_000)
        .await
        .expect("5 -> 6 must succeed");
    assert_eq!(ok6.device.active_session_count, 4);
}

#[tokio::test]
async fn revoke_device_full_signals_registry_revokes_db_and_deletes_push_subscriptions() {
    let storage = open_test_storage().await;
    let service = RemoteAuthService::default();
    let registry = RemoteSessionRegistry::new();
    let now = 1_700_000_500_000u64;

    let key1 = deterministic_signing_key(41);
    let key2 = deterministic_signing_key(42);
    let (reg1, _) =
        register_test_passkey(&service, &storage, &key1, b"cred-rev-1", "Device 1", now).await;
    let (reg2, _) = register_test_passkey(
        &service,
        &storage,
        &key2,
        b"cred-rev-2",
        "Device 2",
        now + 5_000,
    )
    .await;

    // Device 1 に紐づく Push 購読を 1 件登録
    storage
        .upsert_push_subscription(&UpsertPushSubscription {
            subscription_id: "sub-dev1".to_owned(),
            device_id: Some(reg1.device.device_id.clone()),
            endpoint: "https://push.example.com/sub/dev1".to_owned(),
            p256dh_b64url: "BAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned(),
            auth_b64url: "AAAAAAAAAAAAAAAAAAAAAA".to_owned(),
            enabled_kinds: vec![AttentionKind::ToolApproval],
            now_ms: now + 6_000,
        })
        .await
        .expect("upsert_push_subscription");

    // Device 1 に 2 セッション、Device 2 に 1 セッションをレジストリ登録
    let mut rx1_a = registry.register_session(&reg1.device.device_id, &reg1.remote_session_id);
    let mut rx1_b = registry.register_session(&reg1.device.device_id, "rsess-extra-ws");
    let rx2 = registry.register_session(&reg2.device.device_id, &reg2.remote_session_id);

    assert_eq!(registry.active_session_count(&reg1.device.device_id), 2);
    assert!(!*rx1_a.borrow());
    assert!(!*rx1_b.borrow());
    assert!(!*rx2.borrow());

    // Device 1 を一括失効
    let outcome = revoke_device_full(&storage, &registry, &reg1.device.device_id, now + 10_000)
        .await
        .expect("revoke_device_full should succeed");
    assert!(outcome.revoked);
    assert_eq!(outcome.disconnected_sessions, 2);
    assert_eq!(
        outcome.removed_subscription_ids,
        vec!["sub-dev1".to_owned()]
    );
    assert_eq!(registry.active_session_count(&reg1.device.device_id), 0);

    // 両方の watch::Receiver が即座に true を受信
    rx1_a.changed().await.expect("rx1_a notified");
    rx1_b.changed().await.expect("rx1_b notified");
    assert!(*rx1_a.borrow());
    assert!(*rx1_b.borrow());

    // 無関係な Device 2 のセッションは影響を受けない
    assert!(!*rx2.borrow());
    assert_eq!(registry.active_session_count(&reg2.device.device_id), 1);

    // 失効した Device 1 の Cookie は DB 検証で即拒否
    let dev1_headers = cookie_header_to_request_headers(&reg1.session_cookie_header);
    assert!(
        service
            .validate_session_from_headers(&storage, &dev1_headers, now + 11_000)
            .await
            .unwrap()
            .is_none()
    );

    // Device 2 の単一ログアウト検証
    let mut rx2_mut = rx2;
    let dev2_headers = cookie_header_to_request_headers(&reg2.session_cookie_header);
    let (logged_out, clear_cookie) = service
        .logout_from_headers(&storage, &registry, &dev2_headers, now + 12_000)
        .await
        .expect("logout_from_headers");
    assert!(logged_out);
    assert_eq!(clear_cookie, build_clear_session_cookie());
    assert!(clear_cookie.contains("Max-Age=0"));
    rx2_mut.changed().await.expect("rx2 notified on logout");
    assert!(*rx2_mut.borrow());
}

#[test]
fn csrf_and_proxy_forwarding_header_boundary_checks() {
    // 1. 転送ヘッダなし（純ローカル）
    let mut local_headers = HeaderMap::new();
    local_headers.insert(HOST, HeaderValue::from_static("127.0.0.1:41932"));
    local_headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer abc"));
    local_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    assert!(!has_proxy_forwarding_headers(&local_headers));

    // 2. 各種転送ヘッダ検知
    for header_name in [
        "x-forwarded-for",
        "x-forwarded-proto",
        "x-forwarded-host",
        "forwarded",
        "tailscale-user-login",
        "tailscale-user-name",
        "cf-connecting-ip",
        "true-client-ip",
        "x-real-ip",
    ] {
        let mut h = HeaderMap::new();
        h.insert(
            HeaderName::from_bytes(header_name.as_bytes()).unwrap(),
            HeaderValue::from_static("value"),
        );
        assert!(
            has_proxy_forwarding_headers(&h),
            "must detect forwarding header: {header_name}"
        );
    }

    // 3. CSRF 検証
    let allowed = vec![RP_ORIGIN.to_owned()];
    let policy = CsrfPolicy::new(allowed.clone());

    // 正常 POST (application/json; charset=utf-8)
    let mut ok_post = HeaderMap::new();
    ok_post.insert(ORIGIN, HeaderValue::from_static(RP_ORIGIN));
    ok_post.insert(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("same-origin"),
    );
    ok_post.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    assert!(policy.validate(&ok_post, &Method::POST, false).is_ok());

    // 正常 WebSocket Upgrade (Content-Type 不要)
    let mut ok_ws = HeaderMap::new();
    ok_ws.insert(ORIGIN, HeaderValue::from_static(RP_ORIGIN));
    ok_ws.insert(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("same-origin"),
    );
    assert!(validate_remote_csrf(&ok_ws, &Method::GET, &allowed, true).is_ok());

    // Origin 不一致拒否
    let mut bad_origin = ok_post.clone();
    bad_origin.insert(ORIGIN, HeaderValue::from_static("https://evil.example.com"));
    let err = policy
        .validate(&bad_origin, &Method::POST, false)
        .unwrap_err();
    assert_eq!(err.error_code(), ErrorCode::ForbiddenOrigin);
    assert_eq!(err.http_status(), StatusCode::FORBIDDEN);

    // Sec-Fetch-Site: cross-site / same-site 拒否
    for bad_sfs in ["cross-site", "same-site", "none"] {
        let mut h = ok_post.clone();
        h.insert(
            HeaderName::from_static("sec-fetch-site"),
            HeaderValue::from_static(bad_sfs),
        );
        let err = policy.validate(&h, &Method::POST, false).unwrap_err();
        assert_eq!(err.error_code(), ErrorCode::ForbiddenOrigin);
    }

    // WS での Sec-Fetch-Site: none 拒否
    let mut ws_none = ok_ws.clone();
    ws_none.insert(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("none"),
    );
    assert_eq!(
        policy
            .validate(&ws_none, &Method::GET, true)
            .unwrap_err()
            .error_code(),
        ErrorCode::ForbiddenOrigin
    );

    // POST での不正 Content-Type 拒否
    let mut bad_ct = ok_post.clone();
    bad_ct.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    assert_eq!(
        policy
            .validate(&bad_ct, &Method::POST, false)
            .unwrap_err()
            .error_code(),
        ErrorCode::ForbiddenOrigin
    );
}

async fn start_registration_ceremony(
    service: &RemoteAuthService,
    storage: &SqliteStorage,
    device_name: &str,
    client_key: &str,
    now_ms: u64,
) -> (String, String) {
    let pairing = service
        .start_pairing(storage, RP_ORIGIN, Some(device_name.to_owned()), now_ms)
        .await
        .expect("start_pairing should succeed");
    let token = extract_pair_token_from_url(&pairing.pairing_url);
    let redeemed = service
        .redeem_pairing(storage, &token, now_ms + 100, client_key)
        .await
        .expect("redeem_pairing should succeed");
    let start = service
        .start_registration(
            storage,
            &redeemed.registration_ticket,
            device_name,
            now_ms + 200,
        )
        .await
        .expect("start_registration should succeed");
    let challenge = start.public_key["challenge"]
        .as_str()
        .expect("challenge string")
        .to_owned();
    (start.challenge_id, challenge)
}

#[tokio::test]
async fn cbor_duplicate_keys_and_auth_data_boundaries_rejected() {
    let storage = open_test_storage().await;
    let service = RemoteAuthService::default();
    let now = 1_700_000_600_000u64;
    let signing_key = deterministic_signing_key(51);
    let verifying_key = signing_key.verifying_key();
    let encoded_point = verifying_key.to_sec1_point(false);
    let x = encoded_point.x().expect("x").to_vec();
    let y = encoded_point.y().expect("y").to_vec();

    // 1. COSE_Key 重複整数キー拒否
    {
        let (challenge_id, ch) =
            start_registration_ceremony(&service, &storage, "DupCose", "c-dup-cose", now).await;
        let dup_cose = encode_cbor(&CborValue::Map(vec![
            (CborValue::Integer(1.into()), CborValue::Integer(2.into())),
            (
                CborValue::Integer(3.into()),
                CborValue::Integer((-7).into()),
            ),
            (
                CborValue::Integer(3.into()),
                CborValue::Integer((-7).into()),
            ),
            (
                CborValue::Integer((-1).into()),
                CborValue::Integer(1.into()),
            ),
            (CborValue::Integer((-2).into()), CborValue::Bytes(x.clone())),
            (CborValue::Integer((-3).into()), CborValue::Bytes(y.clone())),
        ]));
        let cid = b"cred-dup-cose";
        let auth_data = build_registration_auth_data(RP_ID, 0x01 | 0x04 | 0x40, 0, cid, &dup_cose);
        let att_obj = build_attestation_object(auth_data);
        let client_data = build_client_data_json("webauthn.create", &ch, RP_ORIGIN, Some(false));
        let req = WebAuthnRegisterFinishRequest {
            challenge_id,
            device_name: "DupCose".to_owned(),
            credential: serde_json::json!({
                "id": URL_SAFE_NO_PAD.encode(cid),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
                }
            }),
        };
        let err = service
            .finish_registration(&storage, &req, now + 300)
            .await
            .expect_err("duplicate COSE_Key label must be rejected");
        assert!(matches!(
            err,
            RemoteAuthError::WebauthnVerificationFailed(_)
        ));
    }

    // 2. COSE_Key 非整数キー拒否
    {
        let (challenge_id, ch) = start_registration_ceremony(
            &service,
            &storage,
            "NonIntCose",
            "c-nonint-cose",
            now + 1_000,
        )
        .await;
        let non_int_cose = encode_cbor(&CborValue::Map(vec![
            (
                CborValue::Text("extra".to_owned()),
                CborValue::Integer(1.into()),
            ),
            (CborValue::Integer(1.into()), CborValue::Integer(2.into())),
            (
                CborValue::Integer(3.into()),
                CborValue::Integer((-7).into()),
            ),
            (
                CborValue::Integer((-1).into()),
                CborValue::Integer(1.into()),
            ),
            (CborValue::Integer((-2).into()), CborValue::Bytes(x.clone())),
            (CborValue::Integer((-3).into()), CborValue::Bytes(y.clone())),
        ]));
        let cid = b"cred-nonint-cose";
        let auth_data =
            build_registration_auth_data(RP_ID, 0x01 | 0x04 | 0x40, 0, cid, &non_int_cose);
        let att_obj = build_attestation_object(auth_data);
        let client_data = build_client_data_json("webauthn.create", &ch, RP_ORIGIN, Some(false));
        let req = WebAuthnRegisterFinishRequest {
            challenge_id,
            device_name: "NonIntCose".to_owned(),
            credential: serde_json::json!({
                "id": URL_SAFE_NO_PAD.encode(cid),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
                }
            }),
        };
        let err = service
            .finish_registration(&storage, &req, now + 1_300)
            .await
            .expect_err("non-integer COSE_Key key must be rejected");
        assert!(matches!(
            err,
            RemoteAuthError::WebauthnVerificationFailed(_)
        ));
    }

    // 3. attestationObject 重複 "authData" 拒否
    {
        let (challenge_id, ch) =
            start_registration_ceremony(&service, &storage, "DupAtt", "c-dup-att", now + 2_000)
                .await;
        let cose_key = build_p256_cose_key(&signing_key);
        let cid = b"cred-dup-att";
        let auth_data = build_registration_auth_data(RP_ID, 0x01 | 0x04 | 0x40, 0, cid, &cose_key);
        let dup_att = encode_cbor(&CborValue::Map(vec![
            (
                CborValue::Text("fmt".to_owned()),
                CborValue::Text("none".to_owned()),
            ),
            (
                CborValue::Text("attStmt".to_owned()),
                CborValue::Map(Vec::new()),
            ),
            (
                CborValue::Text("authData".to_owned()),
                CborValue::Bytes(auth_data.clone()),
            ),
            (
                CborValue::Text("authData".to_owned()),
                CborValue::Bytes(auth_data),
            ),
        ]));
        let client_data = build_client_data_json("webauthn.create", &ch, RP_ORIGIN, Some(false));
        let req = WebAuthnRegisterFinishRequest {
            challenge_id,
            device_name: "DupAtt".to_owned(),
            credential: serde_json::json!({
                "id": URL_SAFE_NO_PAD.encode(cid),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&dup_att),
                }
            }),
        };
        let err = service
            .finish_registration(&storage, &req, now + 2_300)
            .await
            .expect_err("duplicate authData key in attestationObject must be rejected");
        assert!(matches!(
            err,
            RemoteAuthError::WebauthnVerificationFailed(_)
        ));
    }

    // 4. 切詰め authData・credIdLen 境界（0 / >1023 / 公開鍵欠落）拒否
    let cose_key = build_p256_cose_key(&signing_key);
    let mut cred_len_zero = Vec::new();
    cred_len_zero.extend_from_slice(&Sha256::digest(RP_ID.as_bytes()));
    cred_len_zero.push(0x01 | 0x04 | 0x40);
    cred_len_zero.extend_from_slice(&0u32.to_be_bytes());
    cred_len_zero.extend_from_slice(&[0u8; 16]);
    cred_len_zero.extend_from_slice(&0u16.to_be_bytes());
    cred_len_zero.extend_from_slice(&cose_key);

    let mut cred_len_over = Vec::new();
    cred_len_over.extend_from_slice(&Sha256::digest(RP_ID.as_bytes()));
    cred_len_over.push(0x01 | 0x04 | 0x40);
    cred_len_over.extend_from_slice(&0u32.to_be_bytes());
    cred_len_over.extend_from_slice(&[0u8; 16]);
    cred_len_over.extend_from_slice(&1024u16.to_be_bytes());
    cred_len_over.extend_from_slice(&vec![0x42u8; 1024]);
    cred_len_over.extend_from_slice(&cose_key);

    let mut truncated_after_cred_id = Vec::new();
    truncated_after_cred_id.extend_from_slice(&Sha256::digest(RP_ID.as_bytes()));
    truncated_after_cred_id.push(0x01 | 0x04 | 0x40);
    truncated_after_cred_id.extend_from_slice(&0u32.to_be_bytes());
    truncated_after_cred_id.extend_from_slice(&[0u8; 16]);
    truncated_after_cred_id.extend_from_slice(&8u16.to_be_bytes());
    truncated_after_cred_id.extend_from_slice(b"12345678");

    let mut truncated_54 = Vec::new();
    truncated_54.extend_from_slice(&Sha256::digest(RP_ID.as_bytes()));
    truncated_54.push(0x01 | 0x04 | 0x40);
    truncated_54.extend_from_slice(&0u32.to_be_bytes());
    truncated_54.extend_from_slice(&[0u8; 17]); // 37 + 17 = 54 < 55

    for (idx, bad_auth_data) in [
        vec![0u8; 36],
        truncated_54,
        cred_len_zero,
        cred_len_over,
        truncated_after_cred_id,
    ]
    .into_iter()
    .enumerate()
    {
        let ts = now + 3_000 + (idx as u64) * 500;
        let (challenge_id, ch) =
            start_registration_ceremony(&service, &storage, "Bound", &format!("c-bnd-{idx}"), ts)
                .await;
        let att_obj = build_attestation_object(bad_auth_data);
        let client_data = build_client_data_json("webauthn.create", &ch, RP_ORIGIN, Some(false));
        let req = WebAuthnRegisterFinishRequest {
            challenge_id,
            device_name: "Bound".to_owned(),
            credential: serde_json::json!({
                "id": "Y3JlZC1ibmQ",
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
                }
            }),
        };
        let err = service
            .finish_registration(&storage, &req, ts + 300)
            .await
            .expect_err("truncated or out-of-bounds authData must be rejected");
        assert!(matches!(
            err,
            RemoteAuthError::WebauthnVerificationFailed(_)
        ));
    }

    // 5. 登録側 ED=0 余剰バイト / ED=1 拡張欠落・余剰バイト・重複キー拒否、ED=1 正常マップ許可
    let valid_ext = encode_cbor(&CborValue::Map(vec![(
        CborValue::Text("credProps".to_owned()),
        CborValue::Bool(true),
    )]));
    let dup_ext = encode_cbor(&CborValue::Map(vec![
        (CborValue::Text("ext".to_owned()), CborValue::Bool(true)),
        (CborValue::Text("ext".to_owned()), CborValue::Bool(false)),
    ]));
    let mut ext_with_trailing = valid_ext.clone();
    ext_with_trailing.push(0x00);

    let reg_ed_cases: Vec<(u8, Vec<u8>, bool)> = vec![
        (0x01 | 0x04 | 0x40, vec![0x99], false), // ED=0 + trailing
        (0x01 | 0x04 | 0x40 | 0x80, Vec::new(), false), // ED=1 + missing extensions
        (0x01 | 0x04 | 0x40 | 0x80, ext_with_trailing, false), // ED=1 + trailing after map
        (0x01 | 0x04 | 0x40 | 0x80, dup_ext, false), // ED=1 + duplicate ext key
        (0x01 | 0x04 | 0x40 | 0x80, valid_ext.clone(), true), // ED=1 + valid CBOR map
    ];

    for (idx, (flags, suffix, should_succeed)) in reg_ed_cases.into_iter().enumerate() {
        let ts = now + 10_000 + (idx as u64) * 500;
        let (challenge_id, ch) =
            start_registration_ceremony(&service, &storage, "EdReg", &format!("c-ed-{idx}"), ts)
                .await;
        let cid = format!("cred-ed-reg-{idx}");
        let mut auth_data =
            build_registration_auth_data(RP_ID, flags, 0, cid.as_bytes(), &cose_key);
        auth_data.extend_from_slice(&suffix);
        let att_obj = build_attestation_object(auth_data);
        let client_data = build_client_data_json("webauthn.create", &ch, RP_ORIGIN, Some(false));
        let req = WebAuthnRegisterFinishRequest {
            challenge_id,
            device_name: "EdReg".to_owned(),
            credential: serde_json::json!({
                "id": URL_SAFE_NO_PAD.encode(cid.as_bytes()),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
                }
            }),
        };
        let res = service.finish_registration(&storage, &req, ts + 300).await;
        if should_succeed {
            assert!(res.is_ok(), "ED=1 with valid CBOR map must succeed");
        } else {
            assert!(
                matches!(res, Err(RemoteAuthError::WebauthnVerificationFailed(_))),
                "invalid ED/trailing case {idx} must be rejected"
            );
        }
    }

    // 6. 認証側 AT=1 拒否・ED=0 余剰バイト拒否・ED=1 余剰バイト拒否・ED=1 正常マップ許可
    let (_, assert_cred_id) = register_test_passkey(
        &service,
        &storage,
        &signing_key,
        b"cred-assert-ed",
        "AssertEd",
        now + 20_000,
    )
    .await;

    let mut assert_ext_trailing = valid_ext.clone();
    assert_ext_trailing.push(0x01);

    let assert_cases: Vec<(u8, Vec<u8>, bool)> = vec![
        (0x01 | 0x04 | 0x40, Vec::new(), false), // AT=1 in assertion
        (0x01 | 0x04, vec![0xaa], false),        // ED=0 + trailing
        (0x01 | 0x04 | 0x80, Vec::new(), false), // ED=1 + empty
        (0x01 | 0x04 | 0x80, assert_ext_trailing, false), // ED=1 + trailing after map
        (0x01 | 0x04 | 0x80, valid_ext, true),   // ED=1 + valid map
    ];

    for (idx, (flags, suffix, should_succeed)) in assert_cases.into_iter().enumerate() {
        let ts = now + 30_000 + (idx as u64) * 500;
        let start = service
            .start_login(&storage, RP_ORIGIN, ts)
            .await
            .expect("start_login");
        let ch = start.public_key["challenge"].as_str().unwrap();
        let client_data = build_client_data_json("webauthn.get", ch, RP_ORIGIN, Some(false));
        let mut auth_data = build_assertion_auth_data(RP_ID, flags, (idx as u32) + 1);
        auth_data.extend_from_slice(&suffix);
        let sig = sign_assertion(&signing_key, &auth_data, &client_data);
        let req = WebAuthnLoginFinishRequest {
            challenge_id: start.challenge_id,
            credential: serde_json::json!({
                "id": assert_cred_id,
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                    "signature": URL_SAFE_NO_PAD.encode(&sig),
                }
            }),
        };
        let res = service.finish_login(&storage, &req, ts + 100).await;
        if should_succeed {
            assert!(
                res.is_ok(),
                "assertion with ED=1 valid CBOR map must succeed"
            );
        } else {
            assert!(
                matches!(res, Err(RemoteAuthError::WebauthnVerificationFailed(_))),
                "invalid assertion flags/trailing case {idx} must be rejected"
            );
        }
    }
}

#[tokio::test]
async fn duplicate_credential_id_maps_to_webauthn_failed_and_challenge_is_consumed_early() {
    let storage = open_test_storage().await;
    let service = RemoteAuthService::default();
    let now = 1_700_000_700_000u64;
    let key = deterministic_signing_key(61);

    // 1. 重複 credential_id 登録は Storage(500) ではなく WebauthnVerificationFailed(401) へ写像
    let _ = register_test_passkey(&service, &storage, &key, b"cred-dup-id", "First", now).await;
    let (challenge_id, ch) =
        start_registration_ceremony(&service, &storage, "Second", "c-dup-id", now + 5_000).await;
    let cose_key = build_p256_cose_key(&key);
    let auth_data =
        build_registration_auth_data(RP_ID, 0x01 | 0x04 | 0x40, 0, b"cred-dup-id", &cose_key);
    let att_obj = build_attestation_object(auth_data);
    let client_data = build_client_data_json("webauthn.create", &ch, RP_ORIGIN, Some(false));
    let dup_req = WebAuthnRegisterFinishRequest {
        challenge_id,
        device_name: "Second".to_owned(),
        credential: serde_json::json!({
            "id": URL_SAFE_NO_PAD.encode(b"cred-dup-id"),
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj),
            }
        }),
    };
    let err = service
        .finish_registration(&storage, &dup_req, now + 5_300)
        .await
        .expect_err("duplicate credential_id must fail");
    assert!(matches!(
        err,
        RemoteAuthError::WebauthnVerificationFailed(_)
    ));
    assert_eq!(err.error_code(), ErrorCode::WebauthnVerificationFailed);
    assert_eq!(err.http_status(), StatusCode::UNAUTHORIZED);

    // 2. 不正 clientData.type / crossOrigin=true でも challenge が単回消費されること
    let (challenge_id_2, ch_2) =
        start_registration_ceremony(&service, &storage, "EarlyConsume", "c-early", now + 10_000)
            .await;
    let bad_client_data = build_client_data_json("webauthn.get", &ch_2, RP_ORIGIN, Some(true));
    let auth_data_2 =
        build_registration_auth_data(RP_ID, 0x01 | 0x04 | 0x40, 0, b"cred-early-1", &cose_key);
    let att_obj_2 = build_attestation_object(auth_data_2);
    let bad_req = WebAuthnRegisterFinishRequest {
        challenge_id: challenge_id_2.clone(),
        device_name: "EarlyConsume".to_owned(),
        credential: serde_json::json!({
            "id": URL_SAFE_NO_PAD.encode(b"cred-early-1"),
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&bad_client_data),
                "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj_2),
            }
        }),
    };
    let _ = service
        .finish_registration(&storage, &bad_req, now + 10_300)
        .await
        .expect_err("wrong type/crossOrigin must fail");

    // 同じ challenge で正しいリクエストを送り直しても既に消費済みで拒否される
    let good_client_data = build_client_data_json("webauthn.create", &ch_2, RP_ORIGIN, Some(false));
    let retry_req = WebAuthnRegisterFinishRequest {
        challenge_id: challenge_id_2,
        device_name: "EarlyConsume".to_owned(),
        credential: serde_json::json!({
            "id": URL_SAFE_NO_PAD.encode(b"cred-early-1"),
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&good_client_data),
                "attestationObject": URL_SAFE_NO_PAD.encode(&att_obj_2),
            }
        }),
    };
    let retry_err = service
        .finish_registration(&storage, &retry_req, now + 10_400)
        .await
        .expect_err("consumed challenge must not be reusable");
    assert!(matches!(
        retry_err,
        RemoteAuthError::WebauthnVerificationFailed(_)
    ));

    // 3. start_registration で不正 device_name の場合、登録チケットを消費しないこと
    let pairing = service
        .start_pairing(&storage, RP_ORIGIN, None, now + 15_000)
        .await
        .unwrap();
    let tok = extract_pair_token_from_url(&pairing.pairing_url);
    let redeemed = service
        .redeem_pairing(&storage, &tok, now + 15_100, "c-ticket-save")
        .await
        .unwrap();
    let bad_name_err = service
        .start_registration(
            &storage,
            &redeemed.registration_ticket,
            "bad\x07device",
            now + 15_200,
        )
        .await
        .expect_err("control char device_name must fail");
    assert!(matches!(bad_name_err, RemoteAuthError::InvalidParams(_)));

    // 同じ登録チケットが引き続き有効であること
    let ok_start = service
        .start_registration(
            &storage,
            &redeemed.registration_ticket,
            "Good Device",
            now + 15_300,
        )
        .await;
    assert!(
        ok_start.is_ok(),
        "ticket must not be wasted on invalid device_name"
    );
}

#[test]
fn cookie_smuggling_csrf_duplicates_and_rp_origin_edge_cases() {
    // 1. 重複同名 Cookie の Fail-Closed 拒否
    let mut dup_in_one = HeaderMap::new();
    dup_in_one.insert(
        COOKIE,
        HeaderValue::from_str(&format!(
            "{SESSION_COOKIE_NAME}=tok1; {SESSION_COOKIE_NAME}=tok2"
        ))
        .unwrap(),
    );
    assert!(extract_session_cookie(&dup_in_one).is_none());

    let mut dup_across_headers = HeaderMap::new();
    dup_across_headers.append(
        COOKIE,
        HeaderValue::from_str(&format!("{SESSION_COOKIE_NAME}=tok1")).unwrap(),
    );
    dup_across_headers.append(
        COOKIE,
        HeaderValue::from_str(&format!("{SESSION_COOKIE_NAME}=tok2")).unwrap(),
    );
    assert!(extract_session_cookie(&dup_across_headers).is_none());

    let mut dup_empty_and_valid = HeaderMap::new();
    dup_empty_and_valid.insert(
        COOKIE,
        HeaderValue::from_str(&format!(
            "{SESSION_COOKIE_NAME}=; {SESSION_COOKIE_NAME}=validtok"
        ))
        .unwrap(),
    );
    assert!(extract_session_cookie(&dup_empty_and_valid).is_none());

    // 2. 重複 CSRF ヘッダ拒否・application/json-evil 拒否・固定エラー文言・非 WS GET/HEAD 整理
    let allowed = vec![RP_ORIGIN.to_owned()];

    // 重複 Origin
    let mut dup_origin = HeaderMap::new();
    dup_origin.append(ORIGIN, HeaderValue::from_static(RP_ORIGIN));
    dup_origin.append(ORIGIN, HeaderValue::from_static(RP_ORIGIN));
    dup_origin.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    assert!(matches!(
        validate_remote_csrf(&dup_origin, &Method::POST, &allowed, false),
        Err(RemoteAuthError::ForbiddenOrigin(_))
    ));

    // 重複 Sec-Fetch-Site
    let mut dup_sfs = HeaderMap::new();
    dup_sfs.insert(ORIGIN, HeaderValue::from_static(RP_ORIGIN));
    dup_sfs.append(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("same-origin"),
    );
    dup_sfs.append(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("same-origin"),
    );
    dup_sfs.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    assert!(matches!(
        validate_remote_csrf(&dup_sfs, &Method::POST, &allowed, false),
        Err(RemoteAuthError::ForbiddenOrigin(_))
    ));

    // 重複 Content-Type
    let mut dup_ct = HeaderMap::new();
    dup_ct.insert(ORIGIN, HeaderValue::from_static(RP_ORIGIN));
    dup_ct.append(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    dup_ct.append(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    assert!(matches!(
        validate_remote_csrf(&dup_ct, &Method::POST, &allowed, false),
        Err(RemoteAuthError::ForbiddenOrigin(_))
    ));

    // application/json-evil 拒否 & リクエスト由来文字列をエラー文言に埋め込まないこと
    let mut evil_ct = HeaderMap::new();
    evil_ct.insert(ORIGIN, HeaderValue::from_static(RP_ORIGIN));
    evil_ct.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json-evil"),
    );
    let ct_err = validate_remote_csrf(&evil_ct, &Method::POST, &allowed, false).unwrap_err();
    assert!(matches!(ct_err, RemoteAuthError::ForbiddenOrigin(_)));
    assert!(!ct_err.to_string().contains("json-evil"));

    // 非 WS GET/HEAD で Origin 省略時: Sec-Fetch-Site: same-origin / none は許可、両欠落は拒否
    let mut get_sfs_same = HeaderMap::new();
    get_sfs_same.insert(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("same-origin"),
    );
    assert!(validate_remote_csrf(&get_sfs_same, &Method::GET, &allowed, false).is_ok());

    let mut head_sfs_none = HeaderMap::new();
    head_sfs_none.insert(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("none"),
    );
    assert!(validate_remote_csrf(&head_sfs_none, &Method::HEAD, &allowed, false).is_ok());

    let empty_headers = HeaderMap::new();
    assert!(matches!(
        validate_remote_csrf(&empty_headers, &Method::GET, &allowed, false),
        Err(RemoteAuthError::ForbiddenOrigin(_))
    ));
    // WS Upgrade は Origin 必須（Sec-Fetch-Site: same-origin のみでは不可）
    assert!(matches!(
        validate_remote_csrf(&get_sfs_same, &Method::GET, &allowed, true),
        Err(RemoteAuthError::ForbiddenOrigin(_))
    ));

    // 3. validate_rp_origin エッジケース（:443 正規化・数値 IP・@・ポート 0・制御文字・空白・\・..）
    let norm_443 = validate_rp_origin("https://Nexum.Example.com:443").expect(":443 valid");
    assert_eq!(norm_443.rp_id, "nexum.example.com");
    assert_eq!(norm_443.origin, "https://nexum.example.com");

    for invalid in [
        "https://2130706433",
        "https://0x7f000001",
        "https://@example.com",
        "https://example.com:0",
        "https://a..b.example.com",
        "https://example.com\\evil",
        " https://example.com",
        "https://example.com\n",
        "https://ex\tample.com",
    ] {
        assert!(
            matches!(
                validate_rp_origin(invalid),
                Err(RemoteAuthError::InvalidRpOrigin(_))
            ),
            "must reject invalid rp_origin edge case: {invalid:?}"
        );
    }
}

#[tokio::test]
async fn multi_ws_refcount_disconnect_and_validate_and_register_toctou() {
    let storage = open_test_storage().await;
    let service = RemoteAuthService::new(RemoteAuthConfig {
        rate_limit_max_attempts: 2,
        rate_limit_window_ms: 60_000,
        ..RemoteAuthConfig::default()
    });
    let registry = RemoteSessionRegistry::new();
    let now = 1_700_000_800_000u64;

    // 1. 同一セッションの多重 WS 接続（イベント WS + PTY WS + 別タブ）と参照カウンタ回収
    let mut rx_events = registry.register_session("dev-multi", "rsess-shared");
    let mut rx_pty = registry.register_session("dev-multi", "rsess-shared");
    let mut rx_tab2 = registry.register_session("dev-multi", "rsess-shared");
    assert_eq!(registry.active_session_count("dev-multi"), 1);

    // 1 本目の通常切断（ref_count 3 -> 2）ではセッションは消えず、残り 2 本は有効
    assert!(registry.unregister_session("rsess-shared"));
    assert_eq!(registry.active_session_count("dev-multi"), 1);
    assert!(!*rx_events.borrow());
    assert!(!*rx_pty.borrow());
    assert!(!*rx_tab2.borrow());

    // 端末失効で残存する全受信者へ同時に true が届く
    assert_eq!(registry.revoke_device("dev-multi"), 1);
    assert_eq!(registry.active_session_count("dev-multi"), 0);
    rx_events.changed().await.expect("rx_events notified");
    rx_pty.changed().await.expect("rx_pty notified");
    rx_tab2.changed().await.expect("rx_tab2 notified");
    assert!(*rx_events.borrow());
    assert!(*rx_pty.borrow());
    assert!(*rx_tab2.borrow());

    // 参照カウンタが 0 になるまで保持され、0 で完全回収されることも確認
    let _rx_a = registry.register_session("dev-rc", "rsess-rc");
    let _rx_b = registry.register_session("dev-rc", "rsess-rc");
    assert!(registry.unregister_session("rsess-rc"));
    assert_eq!(registry.active_session_count("dev-rc"), 1);
    assert!(registry.unregister_session("rsess-rc"));
    assert_eq!(registry.active_session_count("dev-rc"), 0);
    assert!(!registry.unregister_session("rsess-rc"));

    // 2. validate_and_register_session の正常登録と失効後拒否（TOCTOU 閉鎖 API）
    let key = deterministic_signing_key(71);
    let (reg, _) =
        register_test_passkey(&service, &storage, &key, b"cred-toctou", "ToctouDev", now).await;
    let headers = cookie_header_to_request_headers(&reg.session_cookie_header);

    let (session_a, mut rx_a) = service
        .validate_and_register_session(&storage, &registry, &headers, now + 5_000)
        .await
        .expect("validate_and_register_session ok")
        .expect("valid session");
    let (session_b, mut rx_b) = service
        .validate_and_register_session(&storage, &registry, &headers, now + 5_100)
        .await
        .expect("second ws validate_and_register_session ok")
        .expect("valid session for second ws");
    assert_eq!(session_a.remote_session_id, reg.remote_session_id);
    assert_eq!(session_b.remote_session_id, reg.remote_session_id);
    assert_eq!(registry.active_session_count(&reg.device.device_id), 1);

    // 端末失効で両方の WS に即時通知され、直後の再登録は Ok(None) かつレジストリ残留ゼロ
    let outcome = revoke_device_full(&storage, &registry, &reg.device.device_id, now + 6_000)
        .await
        .expect("revoke_device_full");
    assert!(outcome.revoked);
    assert_eq!(outcome.disconnected_sessions, 1);
    rx_a.changed().await.expect("rx_a notified");
    rx_b.changed().await.expect("rx_b notified");
    assert!(*rx_a.borrow());
    assert!(*rx_b.borrow());

    let after_revoke = service
        .validate_and_register_session(&storage, &registry, &headers, now + 6_100)
        .await
        .expect("validate_and_register_session after revoke");
    assert!(after_revoke.is_none());
    assert_eq!(registry.active_session_count(&reg.device.device_id), 0);

    // 3. 長大 client_key (>128B) の SHA-256 正規化レート制限
    let long_key = "k".repeat(512);
    let _ = service
        .redeem_pairing(&storage, "bad-1", now + 10_000, &long_key)
        .await;
    let _ = service
        .redeem_pairing(&storage, "bad-2", now + 10_100, &long_key)
        .await;
    let limited = service
        .redeem_pairing(&storage, "bad-3", now + 10_200, &long_key)
        .await
        .expect_err("long client_key must still be rate-limited");
    assert!(matches!(limited, RemoteAuthError::RateLimited { .. }));
}
