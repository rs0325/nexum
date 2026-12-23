#![forbid(unsafe_code)]
//! M5 横断 E2E テスト（二層認証・QR+WebAuthn+Close 4401・Attention→Web Push/Webhook・5 ソース移植/FTS5/Fork・PWA 静的配信）。

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as CborValue;
use futures_util::StreamExt;
use nexum_contracts::{
    AttentionKind, AuthLayer, DaemonEvent, DriverAvailability, DriverCapabilities, DriverTurnInput,
    ImportDiscoverResult, ImportExecuteResult, ImportPreviewResult, ImportSourceKind,
    JSONRPC_VERSION, JsonRpcRequest, JsonRpcResponse, NormalizedAgentEvent, PairingRedeemResponse,
    PushSubscriptionListResult, PushSubscriptionRecord, PushVapidPublicKeyResult,
    PushWebhookListResult, PushWebhookRecord, RemoteAccessStatusResult, RemoteAuthLogoutResponse,
    RemoteAuthMode, RemoteAuthStatusResponse, RemoteDeviceListResult, RemoteDeviceRevokeResult,
    RemotePairingStartResult, SessionEventsResult, SessionSearchResult, SessionSendTurnResult,
    SessionSummary, TurnStopReason, WebAuthnLoginFinishResponse, WebAuthnLoginStartResponse,
    WebAuthnRegisterFinishResponse, WebAuthnRegisterStartResponse, WorkspaceRecord,
    WsServerEnvelope,
};
use nexum_core::brand::BrandConfig;
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::new_id;
use nexum_core::secrets::{SecretStore, SecretStoreError, SecretString};
use nexumd::web_push::{
    PushNotificationPayload, decrypt_aes128gcm, verify_vapid_authorization_header,
};
use nexumd::{DaemonOptions, RunningDaemon, ServerConfig, start_daemon_with_options};
use p256::SecretKey;
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{DerSignature, SigningKey};
use p256::elliptic_curve::sec1::ToSec1Point;
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue as TungHeaderValue;

// =========================================================================
// 共通テストヘルパー（インメモリ SecretStore・RPC クライアント・WebAuthn 合成器）
// =========================================================================

#[derive(Default)]
struct InMemorySecretStore {
    map: Mutex<HashMap<String, String>>,
}

impl SecretStore for InMemorySecretStore {
    fn is_available(&self) -> Result<(), SecretStoreError> {
        Ok(())
    }

    fn set_provider_key(
        &self,
        provider_id: &str,
        secret: SecretString,
    ) -> Result<(), SecretStoreError> {
        self.map
            .lock()
            .expect("lock secret store")
            .insert(provider_id.to_owned(), secret.expose_secret().to_owned());
        Ok(())
    }

    fn get_provider_key(
        &self,
        provider_id: &str,
    ) -> Result<Option<SecretString>, SecretStoreError> {
        Ok(self
            .map
            .lock()
            .expect("lock secret store")
            .get(provider_id)
            .cloned()
            .map(SecretString::new))
    }

    fn delete_provider_key(&self, provider_id: &str) -> Result<bool, SecretStoreError> {
        Ok(self
            .map
            .lock()
            .expect("lock secret store")
            .remove(provider_id)
            .is_some())
    }
}

async fn start_test_daemon(
    data_dir: PathBuf,
    extra_drivers: Vec<Arc<dyn AgentDriver>>,
    mut options: DaemonOptions,
) -> (RunningDaemon, Arc<InMemorySecretStore>) {
    let secrets = Arc::new(InMemorySecretStore::default());
    if options.secret_store.is_none() {
        options.secret_store = Some(Arc::clone(&secrets) as Arc<dyn SecretStore>);
    }
    let config = ServerConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        data_dir,
        heartbeat_interval: Duration::from_secs(30),
    };
    let daemon = start_daemon_with_options(config, extra_drivers, options)
        .await
        .expect("start test daemon");
    (daemon, secrets)
}

async fn rpc_call_raw(
    client: &Client,
    addr: SocketAddr,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    method: &str,
    params: Option<Value>,
) -> (StatusCode, Value) {
    let req = JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: json!(1),
        method: method.to_owned(),
        params,
    };
    let mut builder = client
        .post(format!("http://{addr}/api/rpc"))
        .header("content-type", "application/json");
    if let Some(tok) = token {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let resp = builder.json(&req).send().await.expect("send rpc request");
    let status = resp.status();
    let body: Value = resp.json().await.expect("parse rpc json");
    (status, body)
}

async fn rpc_ok<T: DeserializeOwned>(
    client: &Client,
    addr: SocketAddr,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    method: &str,
    params: Option<Value>,
) -> T {
    let (status, body) = rpc_call_raw(client, addr, token, extra_headers, method, params).await;
    assert_eq!(status, StatusCode::OK, "rpc {method} failed: {body}");
    let rpc_resp: JsonRpcResponse = serde_json::from_value(body).expect("parse JsonRpcResponse");
    assert!(
        rpc_resp.error.is_none(),
        "rpc {method} returned error: {:?}",
        rpc_resp.error
    );
    serde_json::from_value(rpc_resp.result.expect("missing result")).expect("deserialize result")
}

fn extract_cookie_pair(resp: &reqwest::Response) -> String {
    for val in resp.headers().get_all("set-cookie") {
        let s = val.to_str().expect("utf8 set-cookie");
        if s.starts_with("__Host-nexum_session=") {
            return s.split(';').next().unwrap().to_owned();
        }
    }
    panic!("missing __Host-nexum_session Set-Cookie header");
}

struct TestPasskey {
    signing_key: SigningKey,
    credential_id: Vec<u8>,
}

impl TestPasskey {
    fn generate() -> Self {
        let mut scalar = [0u8; 32];
        getrandom::fill(&mut scalar).expect("csprng scalar");
        let secret = SecretKey::from_slice(&scalar).expect("valid p256 scalar");
        let signing_key = SigningKey::from(&secret);
        let mut cred_id = vec![0u8; 24];
        getrandom::fill(&mut cred_id).expect("csprng cred id");
        Self {
            signing_key,
            credential_id: cred_id,
        }
    }

    fn credential_id_b64url(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.credential_id)
    }

    fn build_registration_credential(&self, challenge: &str, rp_id: &str, origin: &str) -> Value {
        let client_data = json!({
            "type": "webauthn.create",
            "challenge": challenge,
            "origin": origin,
            "crossOrigin": false,
        });
        let client_data_bytes = serde_json::to_vec(&client_data).expect("serialize clientData");

        let verifying = self.signing_key.verifying_key();
        let point = verifying.to_sec1_point(false);
        let sec1 = point.as_bytes();
        assert_eq!(sec1.len(), 65);
        let x = sec1[1..33].to_vec();
        let y = sec1[33..65].to_vec();

        let cose_key = CborValue::Map(vec![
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
        let mut cose_bytes = Vec::new();
        ciborium::into_writer(&cose_key, &mut cose_bytes).expect("encode cose");

        let mut auth_data = Vec::new();
        auth_data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
        auth_data.push(0x01 | 0x04 | 0x40); // UP | UV | AT
        auth_data.extend_from_slice(&0u32.to_be_bytes()); // signCount = 0
        auth_data.extend_from_slice(&[0u8; 16]); // AAGUID
        auth_data.extend_from_slice(&(self.credential_id.len() as u16).to_be_bytes());
        auth_data.extend_from_slice(&self.credential_id);
        auth_data.extend_from_slice(&cose_bytes);

        let att_obj = CborValue::Map(vec![
            (
                CborValue::Text("fmt".to_owned()),
                CborValue::Text("none".to_owned()),
            ),
            (
                CborValue::Text("attStmt".to_owned()),
                CborValue::Map(vec![]),
            ),
            (
                CborValue::Text("authData".to_owned()),
                CborValue::Bytes(auth_data),
            ),
        ]);
        let mut att_bytes = Vec::new();
        ciborium::into_writer(&att_obj, &mut att_bytes).expect("encode attObj");

        let id_b64 = self.credential_id_b64url();
        json!({
            "id": id_b64,
            "rawId": id_b64,
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data_bytes),
                "attestationObject": URL_SAFE_NO_PAD.encode(&att_bytes),
                "transports": ["internal"],
            }
        })
    }

    fn build_assertion_credential(
        &self,
        challenge: &str,
        rp_id: &str,
        origin: &str,
        sign_count: u32,
    ) -> Value {
        let client_data = json!({
            "type": "webauthn.get",
            "challenge": challenge,
            "origin": origin,
            "crossOrigin": false,
        });
        let client_data_bytes = serde_json::to_vec(&client_data).expect("serialize clientData");

        let mut auth_data = Vec::new();
        auth_data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
        auth_data.push(0x01 | 0x04); // UP | UV
        auth_data.extend_from_slice(&sign_count.to_be_bytes());

        let client_data_hash = Sha256::digest(&client_data_bytes);
        let mut signed_data = Vec::with_capacity(auth_data.len() + client_data_hash.len());
        signed_data.extend_from_slice(&auth_data);
        signed_data.extend_from_slice(&client_data_hash);

        let sig: DerSignature = self.signing_key.sign(&signed_data);
        let id_b64 = self.credential_id_b64url();
        json!({
            "id": id_b64,
            "rawId": id_b64,
            "type": "public-key",
            "response": {
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data_bytes),
                "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                "signature": URL_SAFE_NO_PAD.encode(sig.as_bytes()),
            }
        })
    }
}

async fn pair_and_register_remote_device(
    client: &Client,
    addr: SocketAddr,
    loopback_token: &str,
    rp_origin: &str,
    rp_id: &str,
    device_name: &str,
) -> (TestPasskey, String, String) {
    let pairing: RemotePairingStartResult = rpc_ok(
        client,
        addr,
        Some(loopback_token),
        &[],
        "remote_access.pairing.start",
        Some(json!({
            "rp_origin": rp_origin,
            "device_label_hint": device_name,
        })),
    )
    .await;

    assert!(
        pairing
            .pairing_url
            .starts_with(&format!("{rp_origin}/#pair="))
    );
    assert!(pairing.qr_svg.contains("<svg"));
    let raw_token = pairing
        .pairing_url
        .split("#pair=")
        .nth(1)
        .expect("pair token in fragment");

    let redeem_resp = client
        .post(format!("http://{addr}/api/auth/pairing/redeem"))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("x-forwarded-for", "192.0.2.10")
        .header("origin", rp_origin)
        .json(&json!({ "token": raw_token }))
        .send()
        .await
        .expect("redeem pairing");
    assert_eq!(redeem_resp.status(), StatusCode::OK);
    let redeemed: PairingRedeemResponse = redeem_resp.json().await.expect("parse redeem");

    let reg_start_resp = client
        .post(format!("http://{addr}/api/auth/webauthn/register/start"))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("x-forwarded-for", "192.0.2.10")
        .header("origin", rp_origin)
        .json(&json!({
            "registration_ticket": redeemed.registration_ticket,
            "device_name": device_name,
        }))
        .send()
        .await
        .expect("register start");
    assert_eq!(reg_start_resp.status(), StatusCode::OK);
    let reg_start: WebAuthnRegisterStartResponse =
        reg_start_resp.json().await.expect("parse reg start");
    let challenge = reg_start.public_key["challenge"]
        .as_str()
        .expect("challenge in public_key");

    let passkey = TestPasskey::generate();
    let credential = passkey.build_registration_credential(challenge, rp_id, rp_origin);

    let reg_finish_resp = client
        .post(format!("http://{addr}/api/auth/webauthn/register/finish"))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("x-forwarded-for", "192.0.2.10")
        .header("origin", rp_origin)
        .json(&json!({
            "challenge_id": reg_start.challenge_id,
            "device_name": device_name,
            "credential": credential,
        }))
        .send()
        .await
        .expect("register finish");
    assert_eq!(reg_finish_resp.status(), StatusCode::OK);
    let cookie = extract_cookie_pair(&reg_finish_resp);
    let finished: WebAuthnRegisterFinishResponse =
        reg_finish_resp.json().await.expect("parse reg finish");
    assert!(finished.authenticated);

    (passkey, finished.device.device_id, cookie)
}

// =========================================================================
// シナリオ 1 & 2: 二層認証境界・CSRF・QR+WebAuthn・端末失効 Close 4401・クローン検知・Logout
// =========================================================================

#[tokio::test]
async fn scenario_1_and_2_dual_auth_csrf_webauthn_and_ws_close_4401() {
    let tmp = TempDir::new().expect("temp dir");
    let ws_dir = tmp.path().join("workspace");
    fs::create_dir_all(&ws_dir).expect("create workspace dir");
    let (daemon, _secrets) = start_test_daemon(
        tmp.path().join("data"),
        Vec::new(),
        DaemonOptions {
            push_allow_loopback_for_tests: true,
            ..DaemonOptions::default()
        },
    )
    .await;
    let client = Client::builder().no_gzip().build().unwrap();
    let rp_id = "mybox.ts.net";
    let rp_origin = "https://mybox.ts.net";

    let page = client
        .get(format!("http://{}/", daemon.addr))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("x-forwarded-for", "192.0.2.10")
        .send()
        .await
        .unwrap();
    if cfg!(embedded_web) {
        assert_eq!(page.status(), StatusCode::OK);
        assert!(
            page.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("script-src 'self'")
        );
        let html = page.bytes().await.unwrap();
        for encoding in ["gzip", "br, gzip;q=0"] {
            let url = format!("http://{}/nested/page", daemon.addr);
            let res = client
                .get(&url)
                .header("accept-encoding", encoding)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert!(
                res.headers()
                    .get_all("vary")
                    .iter()
                    .any(|v| v == "Accept-Encoding")
            );
            let head = client
                .head(&url)
                .header("accept-encoding", encoding)
                .send()
                .await
                .unwrap();
            assert_eq!(
                head.headers()["content-length"],
                res.headers()["content-length"]
            );
            assert_eq!(
                head.headers().get("content-encoding"),
                res.headers().get("content-encoding")
            );
            assert!(head.bytes().await.unwrap().is_empty());
            if encoding == "gzip" {
                use std::io::Read;
                assert_eq!(res.headers()["content-encoding"], "gzip");
                let mut decoded = Vec::new();
                flate2::read::GzDecoder::new(&res.bytes().await.unwrap()[..])
                    .read_to_end(&mut decoded)
                    .unwrap();
                assert_eq!(decoded, html);
            } else {
                assert!(!res.headers().contains_key("content-encoding"));
                assert_eq!(res.bytes().await.unwrap(), html);
            }
        }
    } else {
        assert_eq!(page.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(page.headers()["cache-control"], "no-store");
        assert!(
            page.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("default-src 'none'")
        );
        let text = page.text().await.unwrap();
        assert!(text.contains("Web UI"));
        assert!(!text.contains(tmp.path().to_str().unwrap()));
    }

    // 1. Loopback Bearer は通過
    let status_local: RemoteAccessStatusResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "remote_access.status",
        None,
    )
    .await;
    assert_eq!(status_local.auth_mode, RemoteAuthMode::LoopbackToken);
    assert!(
        status_local
            .recommended_tailscale_command
            .contains(&format!("http://127.0.0.1:{}", daemon.addr.port()))
    );

    // 2. X-Forwarded-Proto: https 付与時は daemon.token Bearer でも無条件拒否 (401)
    let (st, _) = rpc_call_raw(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", rp_id),
            ("origin", rp_origin),
        ],
        "system.ping",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 3. cross-site Sec-Fetch-Site は初回未ペアリング状態でも 403 Forbidden
    let (st_evil, body_evil) = rpc_call_raw(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", rp_id),
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://evil.example"),
        ],
        "system.ping",
        None,
    )
    .await;
    assert_eq!(st_evil, StatusCode::FORBIDDEN);
    assert_eq!(body_evil["error"]["code"], "forbidden_origin");

    // 4. 未認証リモート /ws と /ws/pty/{id} はすべて 401
    let ws_unauth_req = {
        let mut r = format!("ws://{}/ws?token={}", daemon.addr, daemon.token)
            .into_client_request()
            .expect("ws req");
        r.headers_mut()
            .insert("x-forwarded-proto", TungHeaderValue::from_static("https"));
        r.headers_mut()
            .insert("x-forwarded-host", TungHeaderValue::from_static(rp_id));
        r.headers_mut()
            .insert("origin", TungHeaderValue::from_static(rp_origin));
        r
    };
    let ws_err = tokio_tungstenite::connect_async(ws_unauth_req)
        .await
        .expect_err("unauth remote /ws must fail");
    assert!(
        format!("{ws_err}").contains("401"),
        "expected 401 on remote /ws, got: {ws_err}"
    );

    let pty_unauth_req = {
        let mut r = format!(
            "ws://{}/ws/pty/pty_probe?token={}",
            daemon.addr, daemon.token
        )
        .into_client_request()
        .expect("pty ws req");
        r.headers_mut()
            .insert("x-forwarded-proto", TungHeaderValue::from_static("https"));
        r.headers_mut()
            .insert("x-forwarded-host", TungHeaderValue::from_static(rp_id));
        r.headers_mut()
            .insert("origin", TungHeaderValue::from_static(rp_origin));
        r
    };
    let pty_err = tokio_tungstenite::connect_async(pty_unauth_req)
        .await
        .expect_err("unauth remote /ws/pty must fail");
    assert!(
        format!("{pty_err}").contains("401"),
        "expected 401 on remote /ws/pty, got: {pty_err}"
    );

    // 5. Loopback イベント監視 WS を接続しておく
    let loopback_ws_url = format!("ws://{}/ws?token={}", daemon.addr, daemon.token);
    let (mut loopback_ws, _) = tokio_tungstenite::connect_async(&loopback_ws_url)
        .await
        .expect("connect loopback ws");
    let _connected = loopback_ws.next().await.expect("connected frame");

    // 6. QR ペアリング → 実 P-256 WebAuthn 登録 → Cookie 取得
    let (passkey, device_id, cookie1) = pair_and_register_remote_device(
        &client,
        daemon.addr,
        &daemon.token,
        rp_origin,
        rp_id,
        "Test Phone",
    )
    .await;

    // /api/auth/status が remote_passkey + device_id を返す
    let auth_status: RemoteAuthStatusResponse = client
        .get(format!("http://{}/api/auth/status", daemon.addr))
        .header("cookie", &cookie1)
        .send()
        .await
        .expect("get auth status")
        .json()
        .await
        .expect("parse auth status");
    assert!(auth_status.authenticated);
    assert_eq!(auth_status.auth_mode, RemoteAuthMode::RemotePasskey);
    assert_eq!(auth_status.device_id.as_deref(), Some(device_id.as_str()));
    assert!(auth_status.has_registered_passkeys);

    // 7. リモートセッションからの remote_access.pairing.start は ForbiddenOrigin で拒否
    let remote_headers = [
        ("x-forwarded-for", "192.0.2.10"),
        ("x-forwarded-proto", "https"),
        ("x-forwarded-host", rp_id),
        ("origin", rp_origin),
        ("cookie", cookie1.as_str()),
    ];
    let (st_pair, body_pair) = rpc_call_raw(
        &client,
        daemon.addr,
        None,
        &remote_headers,
        "remote_access.pairing.start",
        Some(json!({ "rp_origin": rp_origin })),
    )
    .await;
    assert_eq!(st_pair, StatusCode::OK);
    assert_eq!(body_pair["error"]["code"], "forbidden_origin");

    // 7b. X-Forwarded-Host: evil.example + Origin: https://evil.example の無検証反射を 403 で拒否
    let (st_reflect_cookie, body_reflect_cookie) = rpc_call_raw(
        &client,
        daemon.addr,
        None,
        &[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "evil.example"),
            ("origin", "https://evil.example"),
            ("cookie", cookie1.as_str()),
        ],
        "system.ping",
        None,
    )
    .await;
    assert_eq!(st_reflect_cookie, StatusCode::FORBIDDEN);
    assert_eq!(body_reflect_cookie["error"]["code"], "forbidden_origin");

    let (st_reflect_no_cookie, body_reflect_no_cookie) = rpc_call_raw(
        &client,
        daemon.addr,
        None,
        &[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "evil.example"),
            ("origin", "https://evil.example"),
        ],
        "system.ping",
        None,
    )
    .await;
    assert_eq!(st_reflect_no_cookie, StatusCode::FORBIDDEN);
    assert_eq!(body_reflect_no_cookie["error"]["code"], "forbidden_origin");

    // 7c. /api/auth/webauthn/login/start への重複 Origin ヘッダを 403 ForbiddenOrigin で拒否
    let dup_origin_resp = client
        .post(format!(
            "http://{}/api/auth/webauthn/login/start",
            daemon.addr
        ))
        .header("origin", rp_origin)
        .header("origin", "https://evil.example")
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("dup origin login start");
    assert_eq!(dup_origin_resp.status(), StatusCode::FORBIDDEN);
    let dup_origin_body: Value = dup_origin_resp.json().await.expect("parse dup origin err");
    assert_eq!(dup_origin_body["code"], "forbidden_origin");

    // 8. リモートセッションから端末一覧取得 & Push 購読を紐付け登録
    let dev_list: RemoteDeviceListResult = rpc_ok(
        &client,
        daemon.addr,
        None,
        &remote_headers,
        "remote_access.device.list",
        None,
    )
    .await;
    assert_eq!(
        dev_list.current_device_id.as_deref(),
        Some(device_id.as_str())
    );
    assert_eq!(dev_list.devices.len(), 1);

    let sub_key = generate_test_ua_keys();
    let sub_rec: PushSubscriptionRecord = rpc_ok(
        &client,
        daemon.addr,
        None,
        &remote_headers,
        "push.subscribe",
        Some(json!({
            "endpoint": "http://127.0.0.1:19999/dummy-sub",
            "p256dh_b64url": sub_key.p256dh_b64url,
            "auth_b64url": sub_key.auth_b64url,
        })),
    )
    .await;
    assert_eq!(sub_rec.device_id.as_deref(), Some(device_id.as_str()));

    // 9. WebAuthn ログイン (空 JSON `{}` 受理) → signCount=5 成功 → signCount=3 クローン検知 → /api/auth/logout
    let login_start_resp = client
        .post(format!(
            "http://{}/api/auth/webauthn/login/start",
            daemon.addr
        ))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("x-forwarded-for", "192.0.2.10")
        .header("origin", rp_origin)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("login start");
    assert_eq!(login_start_resp.status(), StatusCode::OK);
    let login_start: WebAuthnLoginStartResponse =
        login_start_resp.json().await.expect("parse login start");
    let login_chal = login_start.public_key["challenge"]
        .as_str()
        .expect("login challenge");
    let assertion_ok = passkey.build_assertion_credential(login_chal, rp_id, rp_origin, 5);
    let login_finish_resp = client
        .post(format!(
            "http://{}/api/auth/webauthn/login/finish",
            daemon.addr
        ))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("x-forwarded-for", "192.0.2.10")
        .header("origin", rp_origin)
        .json(&json!({
            "challenge_id": login_start.challenge_id,
            "credential": assertion_ok,
        }))
        .send()
        .await
        .expect("login finish");
    assert_eq!(login_finish_resp.status(), StatusCode::OK);
    let cookie2 = extract_cookie_pair(&login_finish_resp);
    let login_fin: WebAuthnLoginFinishResponse =
        login_finish_resp.json().await.expect("parse login finish");
    assert!(login_fin.authenticated);
    assert_eq!(login_fin.device_id, device_id);

    let (status, body) = rpc_call_raw(
        &client,
        daemon.addr,
        None,
        &[
            ("x-forwarded-for", "192.0.2.10"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", rp_id),
            ("origin", rp_origin),
            ("cookie", cookie2.as_str()),
        ],
        "workspace.list",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["result"]["workspaces"].is_array());

    // signCount 巻き戻し (3 < 5) で PasskeyCloneDetected
    let login_start2: WebAuthnLoginStartResponse = client
        .post(format!(
            "http://{}/api/auth/webauthn/login/start",
            daemon.addr
        ))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("origin", rp_origin)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("login start 2")
        .json()
        .await
        .expect("parse login start 2");
    let clone_assertion = passkey.build_assertion_credential(
        login_start2.public_key["challenge"].as_str().unwrap(),
        rp_id,
        rp_origin,
        3,
    );
    let clone_resp = client
        .post(format!(
            "http://{}/api/auth/webauthn/login/finish",
            daemon.addr
        ))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("origin", rp_origin)
        .json(&json!({
            "challenge_id": login_start2.challenge_id,
            "credential": clone_assertion,
        }))
        .send()
        .await
        .expect("clone finish");
    assert_eq!(clone_resp.status(), StatusCode::UNAUTHORIZED);
    let clone_body: Value = clone_resp.json().await.expect("parse clone err");
    assert_eq!(clone_body["code"], "passkey_clone_detected");

    // /api/auth/logout で cookie2 のみ失効 (空 JSON `{}` 受理)
    let logout_resp = client
        .post(format!("http://{}/api/auth/logout", daemon.addr))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", rp_id)
        .header("origin", rp_origin)
        .header("content-type", "application/json")
        .header("cookie", &cookie2)
        .body("{}")
        .send()
        .await
        .expect("logout");
    assert_eq!(logout_resp.status(), StatusCode::OK);
    let clear_hdr = logout_resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(clear_hdr.contains("Max-Age=0"));
    let logout_body: RemoteAuthLogoutResponse = logout_resp.json().await.expect("parse logout");
    assert!(logout_body.logged_out);

    let (st_logged_out, _) = rpc_call_raw(
        &client,
        daemon.addr,
        None,
        &[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", rp_id),
            ("origin", rp_origin),
            ("cookie", cookie2.as_str()),
        ],
        "system.ping",
        None,
    )
    .await;
    assert_eq!(st_logged_out, StatusCode::UNAUTHORIZED);

    // 10. リモート Cookie で /ws と /ws/pty/{pty_id} を同時接続 → 端末失効で両方即 Close 4401
    let ws_rec: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "workspace.create",
        Some(json!({ "root_path": ws_dir.to_string_lossy() })),
    )
    .await;
    let pty_info: Value = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "pty.create",
        Some(json!({
            "workspace_id": ws_rec.workspace_id,
            "cols": 80,
            "rows": 24,
        })),
    )
    .await;
    let pty_id = pty_info["pty_id"].as_str().expect("pty_id").to_owned();

    let remote_ws_req = {
        let mut r = format!("ws://{}/ws", daemon.addr)
            .into_client_request()
            .expect("remote ws req");
        r.headers_mut().insert(
            "x-forwarded-for",
            TungHeaderValue::from_static("192.0.2.10"),
        );
        r.headers_mut()
            .insert("x-forwarded-proto", TungHeaderValue::from_static("https"));
        r.headers_mut()
            .insert("x-forwarded-host", TungHeaderValue::from_static(rp_id));
        r.headers_mut()
            .insert("origin", TungHeaderValue::from_static(rp_origin));
        r.headers_mut().insert(
            "cookie",
            TungHeaderValue::from_str(&cookie1).expect("cookie header"),
        );
        r
    };
    let (mut remote_ws, _) = tokio_tungstenite::connect_async(remote_ws_req)
        .await
        .expect("connect remote /ws");
    let _remote_connected = remote_ws.next().await.expect("remote connected frame");

    let remote_pty_req = {
        let mut r = format!("ws://{}/ws/pty/{pty_id}", daemon.addr)
            .into_client_request()
            .expect("remote pty req");
        r.headers_mut()
            .insert("x-forwarded-proto", TungHeaderValue::from_static("https"));
        r.headers_mut()
            .insert("x-forwarded-host", TungHeaderValue::from_static(rp_id));
        r.headers_mut()
            .insert("origin", TungHeaderValue::from_static(rp_origin));
        r.headers_mut().insert(
            "cookie",
            TungHeaderValue::from_str(&cookie1).expect("cookie header"),
        );
        r
    };
    let (mut remote_pty_ws, _) = tokio_tungstenite::connect_async(remote_pty_req)
        .await
        .expect("connect remote /ws/pty");

    // 端末失効を実行
    let revoke_res: RemoteDeviceRevokeResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "remote_access.device.revoke",
        Some(json!({ "device_id": device_id })),
    )
    .await;
    assert!(revoke_res.revoked);
    assert!(revoke_res.disconnected_sessions >= 1);

    // 両 WebSocket が Close 4401 ("device_revoked") を即座に受信
    let ws_close = wait_for_close_frame(&mut remote_ws).await;
    assert_eq!(ws_close.0, 4401);
    assert_eq!(ws_close.1, "device_revoked");

    let pty_close = wait_for_close_frame(&mut remote_pty_ws).await;
    assert_eq!(pty_close.0, 4401);
    assert_eq!(pty_close.1, "device_revoked");

    // 失効後の RPC は 401
    let (st_revoked, _) = rpc_call_raw(
        &client,
        daemon.addr,
        None,
        &remote_headers,
        "system.ping",
        None,
    )
    .await;
    assert_eq!(st_revoked, StatusCode::UNAUTHORIZED);

    // Loopback WS で RemoteDevicePaired / RemoteDeviceRevoked / PushSubscriptionRemoved を確認
    let mut saw_paired = false;
    let mut saw_revoked = false;
    let mut saw_sub_removed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !(saw_paired && saw_revoked && saw_sub_removed) && tokio::time::Instant::now() < deadline
    {
        if let Ok(Some(Ok(WsMessage::Text(txt)))) =
            tokio::time::timeout(Duration::from_millis(500), loopback_ws.next()).await
            && let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&txt)
        {
            match env.event {
                DaemonEvent::RemoteDevicePaired { device } if device.device_id == device_id => {
                    saw_paired = true;
                }
                DaemonEvent::RemoteDeviceRevoked { device_id: id } if id == device_id => {
                    saw_revoked = true;
                }
                DaemonEvent::PushSubscriptionRemoved {
                    subscription_id,
                    reason,
                } if subscription_id == sub_rec.subscription_id && reason == "device_revoked" => {
                    saw_sub_removed = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_paired, "expected RemoteDevicePaired event");
    assert!(saw_revoked, "expected RemoteDeviceRevoked event");
    assert!(saw_sub_removed, "expected PushSubscriptionRemoved event");

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

async fn wait_for_close_frame<S>(ws: &mut S) -> (u16, String)
where
    S: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), ws.next()).await {
            Ok(Some(Ok(WsMessage::Close(Some(frame))))) => {
                return (frame.code.into(), frame.reason.to_string());
            }
            Ok(Some(Ok(_))) => continue,
            other => panic!("expected CloseFrame(4401), got: {other:?}"),
        }
    }
    panic!("timed out waiting for CloseFrame(4401)");
}

// =========================================================================
// シナリオ 3: Attention → Web Push (RFC 8291/8292) & Webhook & 410 Gone 自動掃除
// =========================================================================

struct TestUaKeys {
    private_bytes: [u8; 32],
    p256dh_b64url: String,
    auth_secret: [u8; 16],
    auth_b64url: String,
}

fn generate_test_ua_keys() -> TestUaKeys {
    let mut priv_bytes = [0u8; 32];
    getrandom::fill(&mut priv_bytes).expect("csprng ua priv");
    let sk = SecretKey::from_slice(&priv_bytes).expect("valid p256");
    let pub_sec1 = sk.public_key().to_sec1_point(false);
    let mut auth = [0u8; 16];
    getrandom::fill(&mut auth).expect("csprng ua auth");
    TestUaKeys {
        private_bytes: priv_bytes,
        p256dh_b64url: URL_SAFE_NO_PAD.encode(pub_sec1.as_bytes()),
        auth_secret: auth,
        auth_b64url: URL_SAFE_NO_PAD.encode(auth),
    }
}

type CapturedWebPush = (HashMap<String, String>, Vec<u8>);
type CapturedWebhook = (String, HashMap<String, String>, String);

#[derive(Clone, Default)]
struct MockPushCollector {
    web_pushes: Arc<Mutex<Vec<CapturedWebPush>>>,
    webhooks: Arc<Mutex<Vec<CapturedWebhook>>>,
}

async fn start_mock_push_server() -> (SocketAddr, MockPushCollector) {
    let collector = MockPushCollector::default();
    let app = Router::new()
        .route(
            "/push/ok",
            post(
                |State(c): State<MockPushCollector>, headers: HeaderMap, body: Bytes| async move {
                    let hdrs = headers
                        .iter()
                        .filter_map(|(k, v)| {
                            Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))
                        })
                        .collect();
                    c.web_pushes.lock().unwrap().push((hdrs, body.to_vec()));
                    StatusCode::CREATED
                },
            ),
        )
        .route("/push/gone", post(|| async { StatusCode::GONE }))
        .route(
            "/webhook/discord",
            post(
                |State(c): State<MockPushCollector>, headers: HeaderMap, body: Bytes| async move {
                    let hdrs = headers
                        .iter()
                        .filter_map(|(k, v)| {
                            Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))
                        })
                        .collect();
                    c.webhooks.lock().unwrap().push((
                        "discord".to_owned(),
                        hdrs,
                        String::from_utf8_lossy(&body).into_owned(),
                    ));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/webhook/slack",
            post(
                |State(c): State<MockPushCollector>, headers: HeaderMap, body: Bytes| async move {
                    let hdrs = headers
                        .iter()
                        .filter_map(|(k, v)| {
                            Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))
                        })
                        .collect();
                    c.webhooks.lock().unwrap().push((
                        "slack".to_owned(),
                        hdrs,
                        String::from_utf8_lossy(&body).into_owned(),
                    ));
                    StatusCode::OK
                },
            ),
        )
        .route(
            "/webhook/ntfy",
            post(
                |State(c): State<MockPushCollector>, headers: HeaderMap, body: Bytes| async move {
                    let hdrs = headers
                        .iter()
                        .filter_map(|(k, v)| {
                            Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))
                        })
                        .collect();
                    c.webhooks.lock().unwrap().push((
                        "ntfy".to_owned(),
                        hdrs,
                        String::from_utf8_lossy(&body).into_owned(),
                    ));
                    StatusCode::OK
                },
            ),
        )
        .with_state(collector.clone());

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock push");
    let addr = listener.local_addr().expect("mock push addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, collector)
}

struct AttentionEmitDriver;
struct AttentionEmitLive {
    tx: mpsc::Sender<NormalizedAgentEvent>,
}

impl AgentDriver for AttentionEmitDriver {
    fn driver_id(&self) -> &str {
        "mock-attention-push"
    }
    fn display_name(&self) -> &str {
        "Mock Attention Push"
    }
    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: false,
            supports_remote_target: false,
            auth_layer: AuthLayer::PlanCli,
            supports_mid_turn_steer: false,
        }
    }
    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: None,
                reason: None,
            }
        })
    }
    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(
            async move { Ok(Arc::new(AttentionEmitLive { tx: event_tx }) as Arc<dyn LiveSession>) },
        )
    }
}

impl LiveSession for AttentionEmitLive {
    fn external_session_id(&self) -> Option<String> {
        None
    }
    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let _ = self
                .tx
                .send(NormalizedAgentEvent::AttentionRequired {
                    attention_id: new_id("att"),
                    turn_id: input.turn_id.clone(),
                    reason: "secret needed".to_owned(),
                    kind: Some(AttentionKind::SecretInput),
                    title: Some("API Key sk-CANARY-SECRET-9999".to_owned()),
                    description: Some("Enter Bearer CANARY_TOKEN_XYZ".to_owned()),
                    payload_json: Some(r#"{"secret":"sk-CANARY-SECRET-9999"}"#.to_owned()),
                    options: vec![],
                })
                .await;
            let _ = self
                .tx
                .send(NormalizedAgentEvent::AttentionRequired {
                    attention_id: new_id("att"),
                    turn_id: input.turn_id.clone(),
                    reason: "tool approval needed".to_owned(),
                    kind: Some(AttentionKind::ToolApproval),
                    title: Some("Run psql postgres://admin:CANARY_DB_PW@prod".to_owned()),
                    description: Some("curl -H 'Authorization: Bearer CANARY_TOKEN_XYZ'".to_owned()),
                    payload_json: Some(
                        r#"{"tool_name":"bash","command":"psql postgres://admin:CANARY_DB_PW@prod"}"#
                            .to_owned(),
                    ),
                    options: vec![],
                })
                .await;
            let _ = self
                .tx
                .send(NormalizedAgentEvent::AttentionRequired {
                    attention_id: new_id("att"),
                    turn_id: input.turn_id.clone(),
                    reason: "question".to_owned(),
                    kind: Some(AttentionKind::ClarificationQuestion),
                    title: Some("Deploy target? token=sk-CANARY-SECRET-9999".to_owned()),
                    description: None,
                    payload_json: None,
                    options: vec![],
                })
                .await;
            let _ = self
                .tx
                .send(NormalizedAgentEvent::TurnFinished {
                    turn_id: input.turn_id,
                    stop_reason: TurnStopReason::Completed,
                })
                .await;
            Ok(())
        })
    }
    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn scenario_3_attention_web_push_aes128gcm_vapid_410_and_webhooks() {
    let tmp = TempDir::new().expect("temp dir");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).expect("create ws");

    let (mock_addr, collector) = start_mock_push_server().await;
    let (daemon, _secrets) = start_test_daemon(
        tmp.path().join("data"),
        vec![Arc::new(AttentionEmitDriver)],
        DaemonOptions {
            push_allow_loopback_for_tests: true,
            ..DaemonOptions::default()
        },
    )
    .await;
    let client = Client::new();

    // WS 購読して PushSubscriptionRemoved (410 Gone) イベントを確認する
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/ws?token={}", daemon.addr, daemon.token))
            .await
            .expect("connect ws");
    let _ = ws.next().await;

    let vapid: PushVapidPublicKeyResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "push.vapid.public_key",
        None,
    )
    .await;
    assert_eq!(vapid.public_key_b64url.len(), 87);

    let ua_ok = generate_test_ua_keys();
    let ua_gone = generate_test_ua_keys();
    let sub_ok: PushSubscriptionRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "push.subscribe",
        Some(json!({
            "endpoint": format!("http://{mock_addr}/push/ok"),
            "p256dh_b64url": ua_ok.p256dh_b64url,
            "auth_b64url": ua_ok.auth_b64url,
        })),
    )
    .await;
    let sub_gone: PushSubscriptionRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "push.subscribe",
        Some(json!({
            "endpoint": format!("http://{mock_addr}/push/gone"),
            "p256dh_b64url": ua_gone.p256dh_b64url,
            "auth_b64url": ua_gone.auth_b64url,
        })),
    )
    .await;
    assert!(!sub_ok.endpoint_masked.contains("/push/ok"));

    // 3 種 Webhook 登録 (Discord / Slack / ntfy)
    let wh_discord: PushWebhookRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "push.webhook.upsert",
        Some(json!({
            "kind": "discord",
            "name": "Discord Alert",
            "url": format!("http://{mock_addr}/webhook/discord?token=SECRET_WH_TOKEN"),
            "enabled": true,
            "enabled_kinds": ["secret_input", "tool_approval", "clarification_question"],
        })),
    )
    .await;
    let _wh_slack: PushWebhookRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "push.webhook.upsert",
        Some(json!({
            "kind": "slack",
            "name": "Slack Alert",
            "url": format!("http://{mock_addr}/webhook/slack"),
            "enabled": true,
            "enabled_kinds": ["secret_input", "tool_approval", "clarification_question"],
        })),
    )
    .await;
    let _wh_ntfy: PushWebhookRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "push.webhook.upsert",
        Some(json!({
            "kind": "ntfy",
            "name": "Ntfy Alert",
            "url": format!("http://{mock_addr}/webhook/ntfy"),
            "bearer_token": "NTFY_TEST_BEARER",
            "enabled": true,
            "enabled_kinds": ["secret_input", "tool_approval", "clarification_question"],
        })),
    )
    .await;

    // Webhook 一覧に生 URL/トークンが露出していないこと
    let wh_list: PushWebhookListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "push.webhook.list",
        None,
    )
    .await;
    assert_eq!(wh_list.webhooks.len(), 3);
    assert!(!wh_discord.masked_url.contains("SECRET_WH_TOKEN"));

    // セッション作成＆ターン送信で 3 種 Attention (SecretInput, ToolApproval, ClarificationQuestion) を起票
    let ws_rec: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "workspace.create",
        Some(json!({ "root_path": ws_dir.to_string_lossy() })),
    )
    .await;
    let sess: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.create",
        Some(json!({
            "workspace_id": ws_rec.workspace_id,
            "driver_id": "mock-attention-push",
        })),
    )
    .await;
    let _turn: SessionSendTurnResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": sess.session_id,
            "prompt": "trigger attentions",
        })),
    )
    .await;

    // Web Push 3 件 + Webhook 9 件 (3x3) の受信を待機
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let wp_len = collector.web_pushes.lock().unwrap().len();
        let wh_len = collector.webhooks.lock().unwrap().len();
        if wp_len >= 3 && wh_len >= 9 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let web_pushes = collector.web_pushes.lock().unwrap().clone();
    assert_eq!(
        web_pushes.len(),
        3,
        "expected 3 encrypted Web Push deliveries"
    );

    let expected_aud = format!("http://{mock_addr}");
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let canaries = ["sk-CANARY-SECRET-9999", "CANARY_TOKEN_XYZ", "CANARY_DB_PW"];

    for (hdrs, body) in &web_pushes {
        assert_eq!(
            hdrs.get("content-encoding").map(String::as_str),
            Some("aes128gcm")
        );
        let auth_hdr = hdrs.get("authorization").expect("vapid auth header");
        verify_vapid_authorization_header(
            auth_hdr,
            &expected_aud,
            &vapid.public_key_b64url,
            now_secs,
        )
        .expect("VAPID ES256 signature must verify");

        let plaintext = decrypt_aes128gcm(body, &ua_ok.private_bytes, &ua_ok.auth_secret)
            .expect("aes128gcm decrypt must succeed");
        let payload: PushNotificationPayload =
            serde_json::from_slice(&plaintext).expect("parse push payload");
        let serialized = serde_json::to_string(&payload).unwrap();
        for canary in &canaries {
            assert!(
                !serialized.contains(canary),
                "canary secret '{canary}' leaked in Web Push payload: {serialized}"
            );
        }
    }

    // Webhook 配信＆カナリア非漏洩確認
    let webhooks = collector.webhooks.lock().unwrap().clone();
    assert_eq!(webhooks.len(), 9, "expected 9 webhook deliveries");
    for (kind, hdrs, body) in &webhooks {
        for canary in &canaries {
            assert!(
                !body.contains(canary),
                "canary secret '{canary}' leaked in {kind} webhook: {body}"
            );
        }
        if kind == "ntfy" {
            assert_eq!(
                hdrs.get("authorization").map(String::as_str),
                Some("Bearer NTFY_TEST_BEARER")
            );
        }
    }

    // 410 Gone 購読が DB から自動削除されていること
    let subs_after: PushSubscriptionListResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "push.subscription.list",
        None,
    )
    .await;
    assert_eq!(subs_after.subscriptions.len(), 1);
    assert_eq!(
        subs_after.subscriptions[0].subscription_id,
        sub_ok.subscription_id
    );

    // WS で PushSubscriptionRemoved (subscription_gone) イベントを受信していること
    let mut saw_gone = false;
    let ws_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !saw_gone && tokio::time::Instant::now() < ws_deadline {
        if let Ok(Some(Ok(WsMessage::Text(txt)))) =
            tokio::time::timeout(Duration::from_millis(400), ws.next()).await
            && let Ok(env) = serde_json::from_str::<WsServerEnvelope>(&txt)
            && let DaemonEvent::PushSubscriptionRemoved {
                subscription_id,
                reason,
            } = env.event
            && subscription_id == sub_gone.subscription_id
            && reason == "subscription_gone"
        {
            saw_gone = true;
        }
    }
    assert!(saw_gone, "expected PushSubscriptionRemoved for 410 Gone");

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// =========================================================================
// シナリオ 4: 5 ソース移植 → FTS5 検索 → session.fork 異種ドライバー引き継ぎターン完走
// =========================================================================

struct PromptCaptureDriver {
    captured_prompts: Arc<Mutex<Vec<String>>>,
}
struct PromptCaptureLive {
    tx: mpsc::Sender<NormalizedAgentEvent>,
    captured_prompts: Arc<Mutex<Vec<String>>>,
}

impl AgentDriver for PromptCaptureDriver {
    fn driver_id(&self) -> &str {
        "mock-fork"
    }
    fn display_name(&self) -> &str {
        "Mock Fork Driver"
    }
    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: false,
            supports_remote_target: false,
            auth_layer: AuthLayer::PlanCli,
            supports_mid_turn_steer: false,
        }
    }
    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: None,
                reason: None,
            }
        })
    }
    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let captured = Arc::clone(&self.captured_prompts);
        Box::pin(async move {
            Ok(Arc::new(PromptCaptureLive {
                tx: event_tx,
                captured_prompts: captured,
            }) as Arc<dyn LiveSession>)
        })
    }
}

impl LiveSession for PromptCaptureLive {
    fn external_session_id(&self) -> Option<String> {
        None
    }
    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            self.captured_prompts.lock().unwrap().push(input.prompt);
            let _ = self
                .tx
                .send(NormalizedAgentEvent::TextDelta {
                    turn_id: input.turn_id.clone(),
                    delta: "Fork handover acknowledged.".to_owned(),
                })
                .await;
            let _ = self
                .tx
                .send(NormalizedAgentEvent::TurnFinished {
                    turn_id: input.turn_id,
                    stop_reason: TurnStopReason::Completed,
                })
                .await;
            Ok(())
        })
    }
    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn scenario_4_import_5_sources_fts5_and_cross_driver_fork_handover() {
    let tmp = TempDir::new().expect("temp dir");
    let ws_dir = tmp.path().join("workspace");
    let fixtures_dir = tmp.path().join("fixtures");
    fs::create_dir_all(&ws_dir).expect("create ws");
    fs::create_dir_all(&fixtures_dir).expect("create fixtures");

    // 5 形式フィクスチャ（個人情報・ローカル絶対パスゼロ）
    let codex_path = fixtures_dir.join("rollout-codex-001.jsonl");
    fs::write(
        &codex_path,
        concat!(
            r#"{"type":"session_meta","payload":{"id":"codex-sess-01","cwd":"/repo/demo"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"Inspect codex_keyword_alpha"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"Codex analyzed alpha successfully."}}"#,
            "\n"
        ),
    )
    .expect("write codex fixture");

    let gemini_path = fixtures_dir.join("session-gemini-001.json");
    fs::write(
        &gemini_path,
        r#"{"sessionId":"gemini-sess-02","messages":[{"type":"user","content":"Check gemini_keyword_beta"},{"type":"gemini","content":"Gemini checked beta."}]}"#,
    )
    .expect("write gemini fixture");

    let opencode_path = fixtures_dir.join("opencode-export-001.json");
    fs::write(
        &opencode_path,
        r#"{"info":{"id":"opencode-sess-03","title":"OpenCode Plan"},"messages":[{"role":"user","parts":[{"type":"text","text":"Review opencode_keyword_gamma"}]},{"role":"assistant","parts":[{"type":"text","text":"OpenCode reviewed gamma."}]}]}"#,
    )
    .expect("write opencode fixture");

    let claude_path = fixtures_dir.join("claude-sess-04.jsonl");
    fs::write(
        &claude_path,
        concat!(
            r#"{"type":"user","sessionId":"claude-sess-04","message":{"role":"user","content":"Audit claude_keyword_delta"}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"claude-sess-04","message":{"role":"assistant","content":[{"type":"text","text":"Claude audited delta."}]}}"#,
            "\n"
        ),
    )
    .expect("write claude fixture");

    let t3_path = fixtures_dir.join("t3-thread-export-001.json");
    fs::write(
        &t3_path,
        r#"{"thread":{"id":"t3-thread-05","title":"T3 Migration Thread"},"messages":[{"role":"user","content":"Plan t3_keyword_epsilon migration"},{"role":"assistant","content":"T3 prepared epsilon migration steps."}]}"#,
    )
    .expect("write t3 fixture");

    struct MockAvailableNativeDriver {
        id: &'static str,
    }

    impl AgentDriver for MockAvailableNativeDriver {
        fn driver_id(&self) -> &str {
            self.id
        }
        fn display_name(&self) -> &str {
            self.id
        }
        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities {
                supports_streaming: true,
                supports_native_resume: true,
                supports_fork_session: false,
                supports_cancel: false,
                supports_remote_target: false,
                auth_layer: AuthLayer::PlanCli,
                supports_mid_turn_steer: false,
            }
        }
        fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
            Box::pin(async {
                DriverAvailability {
                    available: true,
                    resolved_command: None,
                    reason: None,
                }
            })
        }
        fn start_session<'a>(
            &'a self,
            _spec: SessionStartSpec,
            _event_tx: mpsc::Sender<NormalizedAgentEvent>,
        ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
            Box::pin(async { Err(DriverError::Unavailable("mock native stub".to_owned())) })
        }
    }

    let captured_prompts = Arc::new(Mutex::new(Vec::new()));
    let driver = Arc::new(PromptCaptureDriver {
        captured_prompts: Arc::clone(&captured_prompts),
    });
    let extra_drivers: Vec<Arc<dyn AgentDriver>> = vec![
        driver,
        Arc::new(MockAvailableNativeDriver { id: "acp:codex" }),
        Arc::new(MockAvailableNativeDriver { id: "acp:gemini" }),
        Arc::new(MockAvailableNativeDriver { id: "acp:opencode" }),
        Arc::new(MockAvailableNativeDriver { id: "claude-cli" }),
    ];

    let (daemon, _secrets) = start_test_daemon(
        tmp.path().join("data"),
        extra_drivers,
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();

    let ws_rec: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "workspace.create",
        Some(json!({ "root_path": ws_dir.to_string_lossy() })),
    )
    .await;

    // 1. import.discover で 5 形式すべて検出
    let discovered: ImportDiscoverResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "import.discover",
        Some(json!({ "custom_path": fixtures_dir.to_string_lossy() })),
    )
    .await;
    assert_eq!(discovered.candidates.len(), 5);
    assert!(discovered.candidates.iter().all(|c| !c.already_imported));

    // 2. import.preview + import.execute を全 5 ソースで実行
    let sources = [
        (
            ImportSourceKind::Codex,
            &codex_path,
            true,
            "codex_keyword_alpha",
        ),
        (
            ImportSourceKind::GeminiCli,
            &gemini_path,
            true,
            "gemini_keyword_beta",
        ),
        (
            ImportSourceKind::Opencode,
            &opencode_path,
            true,
            "opencode_keyword_gamma",
        ),
        (
            ImportSourceKind::ClaudeCode,
            &claude_path,
            true,
            "claude_keyword_delta",
        ),
        (
            ImportSourceKind::T3Code,
            &t3_path,
            false,
            "t3_keyword_epsilon",
        ),
    ];

    let mut t3_session_id = String::new();
    for (kind, path, expected_native, keyword) in sources {
        let preview: ImportPreviewResult = rpc_ok(
            &client,
            daemon.addr,
            Some(&daemon.token),
            &[],
            "import.preview",
            Some(json!({
                "source_kind": kind,
                "source_path": path.to_string_lossy(),
            })),
        )
        .await;
        assert!(preview.turn_count >= 2);
        assert_eq!(preview.native_resume_available, expected_native);

        let executed: ImportExecuteResult = rpc_ok(
            &client,
            daemon.addr,
            Some(&daemon.token),
            &[],
            "import.execute",
            Some(json!({
                "workspace_id": ws_rec.workspace_id,
                "source_kind": kind,
                "source_path": path.to_string_lossy(),
                "bind_native_resume": expected_native,
            })),
        )
        .await;
        assert_eq!(
            executed.import_record.native_resume_supported,
            expected_native
        );
        if kind == ImportSourceKind::T3Code {
            assert!(executed.session.external_session_id.is_none());
            t3_session_id = executed.session.session_id.clone();
        }

        // FTS5 検索ヒット確認
        let search: SessionSearchResult = rpc_ok(
            &client,
            daemon.addr,
            Some(&daemon.token),
            &[],
            "session.search",
            Some(json!({
                "workspace_id": ws_rec.workspace_id,
                "query": keyword,
            })),
        )
        .await;
        assert!(
            search
                .hits
                .iter()
                .any(|h| h.session_id == executed.session.session_id),
            "FTS5 search missed {keyword}"
        );
    }

    // 3. t3_code インポートセッションを mock-fork ドライバーへ session.fork
    let forked: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.fork",
        Some(json!({
            "source_session_id": t3_session_id,
            "target_driver_id": "mock-fork",
            "title": "Forked to Mock",
        })),
    )
    .await;
    assert_eq!(
        forked.parent_session_id.as_deref(),
        Some(t3_session_id.as_str())
    );
    assert!(forked.external_session_id.is_none());

    // 4. 初回ターン送信: 親会話コンテキストが DriverTurnInput.prompt に前置注入され、UI UserMessage は汚れない
    let turn1_prompt = "Continue the epsilon migration now";
    let _t1: SessionSendTurnResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": forked.session_id,
            "prompt": turn1_prompt,
        })),
    )
    .await;

    // ターン完了待ち
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let evs: SessionEventsResult = rpc_ok(
            &client,
            daemon.addr,
            Some(&daemon.token),
            &[],
            "session.events",
            Some(json!({ "session_id": forked.session_id })),
        )
        .await;
        if evs
            .events
            .iter()
            .any(|e| matches!(e.event, NormalizedAgentEvent::TurnFinished { .. }))
        {
            // UI UserMessage に <prior_conversation_context> が混入していないこと
            let user_msg = evs
                .events
                .iter()
                .find_map(|e| match &e.event {
                    NormalizedAgentEvent::UserMessage { content, .. } => Some(content.as_str()),
                    _ => None,
                })
                .expect("UserMessage event");
            assert_eq!(user_msg, turn1_prompt);
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // ドライバーが受け取ったプロンプトに親会話コンテキストが注入されていること
    {
        let prompts = captured_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].starts_with("<prior_conversation_context>"));
        assert!(prompts[0].contains("t3_keyword_epsilon"));
        assert!(prompts[0].contains("T3 prepared epsilon migration steps."));
        assert!(prompts[0].ends_with(turn1_prompt));
    }

    // 5. 2 ターン目にはコンテキストが再注入されないこと
    let turn2_prompt = "Second turn without handover";
    let _t2: SessionSendTurnResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": forked.session_id,
            "prompt": turn2_prompt,
        })),
    )
    .await;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(3);
    while captured_prompts.lock().unwrap().len() < 2 && tokio::time::Instant::now() < deadline2 {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    {
        let prompts = captured_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[1], turn2_prompt);
    }

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// =========================================================================
// シナリオ 5: PWA 静的配信・動的 /manifest.webmanifest・/sw.js・SPA fallback 境界
// =========================================================================

#[tokio::test]
async fn scenario_5_pwa_manifest_sw_static_and_spa_fallback_boundary() {
    let tmp = TempDir::new().expect("temp dir");
    let dist_dir = tmp.path().join("web-dist");
    fs::create_dir_all(dist_dir.join("assets")).expect("create dist/assets");
    fs::write(
        dist_dir.join("index.html"),
        "<!doctype html><html><body>NEXUM_SPA_INDEX</body></html>",
    )
    .expect("write index.html");
    fs::write(
        dist_dir.join("sw.js"),
        "self.addEventListener('push', () => {});",
    )
    .expect("write sw.js");
    fs::write(
        dist_dir.join("assets").join("app.js"),
        "console.log('nexum-asset');",
    )
    .expect("write app.js");

    let (daemon, _secrets) = start_test_daemon(
        tmp.path().join("data"),
        Vec::new(),
        DaemonOptions {
            web_dist_dir: Some(dist_dir.clone()),
            ..DaemonOptions::default()
        },
    )
    .await;
    let client = Client::new();
    let brand = BrandConfig::load();

    // 1. /manifest.webmanifest が BrandConfig と一致 & no-cache
    let manifest_resp = client
        .get(format!("http://{}/manifest.webmanifest", daemon.addr))
        .send()
        .await
        .expect("get manifest");
    assert_eq!(manifest_resp.status(), StatusCode::OK);
    assert!(
        manifest_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("application/manifest+json")
    );
    assert_eq!(
        manifest_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    let manifest_json: Value = manifest_resp.json().await.expect("parse manifest");
    assert_eq!(manifest_json["name"], brand.app_name);
    assert_eq!(manifest_json["short_name"], brand.app_name);

    // 2. /sw.js が Service-Worker-Allowed: / & no-cache 付きで配信
    let sw_resp = client
        .get(format!("http://{}/sw.js", daemon.addr))
        .send()
        .await
        .expect("get sw.js");
    assert_eq!(sw_resp.status(), StatusCode::OK);
    assert_eq!(
        sw_resp
            .headers()
            .get("service-worker-allowed")
            .and_then(|v| v.to_str().ok()),
        Some("/")
    );
    assert_eq!(
        sw_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert!(sw_resp.text().await.unwrap().contains("addEventListener"));

    // 3. / および SPA ルートが index.html を返し、/assets/app.js が静的配信される
    let base = format!("http://{}", daemon.addr);
    for path in [
        "api",
        "assets",
        "assets/missing.js",
        "%61pi/missing",
        "a%2fb",
        "a%5cb",
        "a%00b",
        "a%1fb",
        "a%3ab",
        "a.",
        "a%20",
        "Con.txt",
        "aux",
        "PRN",
        "nul.js",
        "COM1.css",
        "lpt9",
    ] {
        let response = client.get(format!("{base}/{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            tmp.path().join("data/daemon.token"),
            dist_dir.join("escape"),
        )
        .unwrap();
        assert_eq!(
            client
                .get(format!("{base}/escape"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    fs::write(dist_dir.join("icon.svg"), "<svg/>").unwrap();
    for (path, mime, cache) in [
        ("nested/page", "text/html", "no-cache"),
        (
            "assets/app.js",
            "application/javascript",
            "public, max-age=31536000, immutable",
        ),
        ("icon.svg", "image/svg+xml", "public, max-age=3600"),
        (
            "manifest.webmanifest",
            "application/manifest+json",
            "no-cache",
        ),
        ("sw.js", "application/javascript", "no-cache"),
    ] {
        let res = client.head(format!("{base}/{path}")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(
            res.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with(mime)
        );
        assert_eq!(res.headers()["cache-control"], cache);
        assert_eq!(res.headers()["x-content-type-options"], "nosniff");
        assert_eq!(res.headers()["referrer-policy"], "no-referrer");
        assert!(res.bytes().await.unwrap().is_empty());
    }
    fs::remove_file(dist_dir.join("sw.js")).unwrap();
    assert_eq!(
        client
            .get(format!("{base}/sw.js"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    for endpoint in [
        "pairing/redeem",
        "webauthn/register/start",
        "webauthn/register/finish",
        "webauthn/login/start",
        "webauthn/login/finish",
        "logout",
    ] {
        for (site, content, origin) in [
            ("cross-site", "application/json", "https://mybox.ts.net"),
            ("same-origin", "text/plain", "https://mybox.ts.net"),
            ("same-origin", "application/json", "https://evil.example"),
        ] {
            let res = client
                .post(format!("{base}/api/auth/{endpoint}"))
                .header("sec-fetch-site", site)
                .header("origin", origin)
                .header("content-type", content)
                .header("x-forwarded-proto", "https")
                .bearer_auth(&daemon.token)
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{endpoint}");
            assert_eq!(
                res.json::<Value>().await.unwrap()["code"],
                "forbidden_origin"
            );
        }
    }
    let root_text = client
        .get(format!("http://{}/", daemon.addr))
        .send()
        .await
        .expect("get /")
        .text()
        .await
        .unwrap();
    assert!(root_text.contains("NEXUM_SPA_INDEX"));

    let spa_text = client
        .get(format!("http://{}/workspaces/demo/triage", daemon.addr))
        .send()
        .await
        .expect("get spa route")
        .text()
        .await
        .unwrap();
    assert!(spa_text.contains("NEXUM_SPA_INDEX"));

    let asset_text = client
        .get(format!("http://{}/assets/app.js", daemon.addr))
        .send()
        .await
        .expect("get asset")
        .text()
        .await
        .unwrap();
    assert!(asset_text.contains("nexum-asset"));

    // 4. /api/unknown や未認証 /api/rpc は絶対に index.html にフォールバックしない
    let api_404 = client
        .get(format!("http://{}/api/unknown", daemon.addr))
        .send()
        .await
        .expect("get /api/unknown");
    assert_eq!(api_404.status(), StatusCode::NOT_FOUND);
    assert!(!api_404.text().await.unwrap().contains("NEXUM_SPA_INDEX"));

    let rpc_401 = client
        .post(format!("http://{}/api/rpc", daemon.addr))
        .header("content-type", "application/json")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"system.ping"}"#)
        .send()
        .await
        .expect("post unauth /api/rpc");
    assert_eq!(rpc_401.status(), StatusCode::UNAUTHORIZED);
    assert!(!rpc_401.text().await.unwrap().contains("NEXUM_SPA_INDEX"));

    // 5. /ws/unknown は SPA フォールバックせず 404 を返す
    let ws_404 = client
        .get(format!("http://{}/ws/unknown", daemon.addr))
        .send()
        .await
        .expect("get /ws/unknown");
    assert_eq!(ws_404.status(), StatusCode::NOT_FOUND);
    assert!(!ws_404.text().await.unwrap().contains("NEXUM_SPA_INDEX"));

    // 6. パストラバーサル（生 `/../`・`%2e%2e`・`%5c..%5c`）で daemon.token が一切漏洩しない
    for encoded_path in ["/%2e%2e/data/daemon.token", "/%5c..%5cdata%5cdaemon.token"] {
        let resp = client
            .get(format!("http://{}{}", daemon.addr, encoded_path))
            .send()
            .await
            .expect("get traversal path");
        let text = resp.text().await.unwrap_or_default();
        assert!(
            !text.contains(&daemon.token),
            "traversal path {encoded_path} leaked daemon.token"
        );
    }

    // クライアント側 URL 正規化を回避して生 `/../data/daemon.token` を直接 TCP 送信
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(daemon.addr)
            .await
            .expect("connect raw tcp");
        let raw_req = format!(
            "GET /../data/daemon.token HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            daemon.addr
        );
        stream
            .write_all(raw_req.as_bytes())
            .await
            .expect("write raw traversal req");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read raw resp");
        let raw_resp = String::from_utf8_lossy(&buf);
        assert!(
            !raw_resp.contains(&daemon.token),
            "raw /../data/daemon.token leaked daemon.token"
        );
        assert!(raw_resp.starts_with("HTTP/1.1 404"));
    }

    fs::remove_file(dist_dir.join("index.html")).unwrap();
    let unavailable = client.get(&base).send().await.unwrap();
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    let diagnostic = unavailable.text().await.unwrap();
    assert!(diagnostic.contains("--web-dist-dir"));
    assert!(!diagnostic.contains(dist_dir.to_str().unwrap()));

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

// =========================================================================
// シナリオ 6: X-Forwarded-For 左端偽装レート制限・非 443 ポート再起動復元・Fork 誤注入/リトライ回帰
// =========================================================================

#[tokio::test]
async fn scenario_6_xff_spoof_rate_limit_and_non_443_origin_restart_restore() {
    let tmp = TempDir::new().expect("temp dir");
    let data_dir = tmp.path().join("data");
    let (daemon, _secrets) =
        start_test_daemon(data_dir.clone(), Vec::new(), DaemonOptions::default()).await;
    let client = Client::new();

    // 1. 毎回異なる左端偽装 IP を含む X-Forwarded-For で 11 回連続送信しても 11 回目が 429 になる
    for attempt in 1..=11u8 {
        let xff = format!("198.51.100.{attempt}, 100.64.0.9");
        let resp = client
            .post(format!("http://{}/api/auth/pairing/redeem", daemon.addr))
            .header("x-forwarded-for", &xff)
            .json(&json!({ "token": "invalid-probe-token" }))
            .send()
            .await
            .expect("send pairing redeem probe");
        if attempt <= 10 {
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "attempt {attempt} should be 401"
            );
        } else {
            assert_eq!(
                resp.status(),
                StatusCode::TOO_MANY_REQUESTS,
                "11th attempt must be rate limited (429) despite spoofed left XFF"
            );
        }
    }

    // 2. 非 443 ポート RP Origin (https://mybox.ts.net:8443) でペアリング完了 → デーモン再起動後に復元される
    let rp_id = "mybox.ts.net";
    let rp_origin_8443 = "https://mybox.ts.net:8443";
    let (_passkey, _device_id, cookie_8443) = pair_and_register_remote_device(
        &client,
        daemon.addr,
        &daemon.token,
        rp_origin_8443,
        rp_id,
        "Port 8443 Device",
    )
    .await;

    daemon.request_shutdown();
    daemon.wait().await.expect("first daemon shutdown");

    // 同一 data_dir で allowed_remote_origins 空のまま再起動
    let (daemon2, _secrets2) =
        start_test_daemon(data_dir, Vec::new(), DaemonOptions::default()).await;

    let status_after: RemoteAccessStatusResult = rpc_ok(
        &client,
        daemon2.addr,
        Some(&daemon2.token),
        &[],
        "remote_access.status",
        None,
    )
    .await;
    assert!(
        status_after
            .detected_rp_origins
            .iter()
            .any(|o| o == rp_origin_8443),
        "non-443 completed pairing origin must be restored after restart: {:?}",
        status_after.detected_rp_origins
    );

    // 再起動後も非 443 Origin での Cookie RPC が 200 で通る
    let (st_ok, _) = rpc_call_raw(
        &client,
        daemon2.addr,
        None,
        &[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "mybox.ts.net:8443"),
            ("origin", rp_origin_8443),
            ("cookie", cookie_8443.as_str()),
        ],
        "system.ping",
        None,
    )
    .await;
    assert_eq!(st_ok, StatusCode::OK);

    daemon2.request_shutdown();
    daemon2.wait().await.expect("second daemon shutdown");
}

struct FailOncePromptCaptureDriver {
    captured_prompts: Arc<Mutex<Vec<String>>>,
    fail_next: Arc<std::sync::atomic::AtomicBool>,
}

struct FailOncePromptCaptureLive {
    tx: mpsc::Sender<NormalizedAgentEvent>,
    captured_prompts: Arc<Mutex<Vec<String>>>,
    fail_next: Arc<std::sync::atomic::AtomicBool>,
}

impl AgentDriver for FailOncePromptCaptureDriver {
    fn driver_id(&self) -> &str {
        "mock-fail-once"
    }
    fn display_name(&self) -> &str {
        "Mock Fail-Once Driver"
    }
    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: false,
            supports_fork_session: false,
            supports_cancel: false,
            supports_remote_target: false,
            auth_layer: AuthLayer::PlanCli,
            supports_mid_turn_steer: false,
        }
    }
    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async {
            DriverAvailability {
                available: true,
                resolved_command: None,
                reason: None,
            }
        })
    }
    fn start_session<'a>(
        &'a self,
        _spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        let captured = Arc::clone(&self.captured_prompts);
        let fail_next = Arc::clone(&self.fail_next);
        Box::pin(async move {
            Ok(Arc::new(FailOncePromptCaptureLive {
                tx: event_tx,
                captured_prompts: captured,
                fail_next,
            }) as Arc<dyn LiveSession>)
        })
    }
}

impl LiveSession for FailOncePromptCaptureLive {
    fn external_session_id(&self) -> Option<String> {
        None
    }
    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if self
                .fail_next
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                return Err(DriverError::ProcessFailed(
                    "simulated transient send_turn failure".to_owned(),
                ));
            }
            self.captured_prompts.lock().unwrap().push(input.prompt);
            let _ = self
                .tx
                .send(NormalizedAgentEvent::TurnFinished {
                    turn_id: input.turn_id,
                    stop_reason: TurnStopReason::Completed,
                })
                .await;
            Ok(())
        })
    }
    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn scenario_7_fork_handover_scoping_and_retry_preservation() {
    let tmp = TempDir::new().expect("temp dir");
    let ws_dir = tmp.path().join("workspace");
    fs::create_dir_all(&ws_dir).expect("create ws");

    let captured_prompts = Arc::new(Mutex::new(Vec::new()));
    let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let driver = Arc::new(FailOncePromptCaptureDriver {
        captured_prompts: Arc::clone(&captured_prompts),
        fail_next: Arc::clone(&fail_next),
    });

    let (daemon, _secrets) = start_test_daemon(
        tmp.path().join("data"),
        vec![driver],
        DaemonOptions::default(),
    )
    .await;
    let client = Client::new();

    let ws_rec: WorkspaceRecord = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "workspace.create",
        Some(json!({ "root_path": ws_dir.to_string_lossy() })),
    )
    .await;

    // 1. 親セッションを作成し 1 ターン完了させる
    let parent: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.create",
        Some(json!({
            "workspace_id": ws_rec.workspace_id,
            "driver_id": "mock-fail-once",
            "title": "Parent Session",
        })),
    )
    .await;
    let _: SessionSendTurnResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": parent.session_id,
            "prompt": "parent_secret_marker_xyz",
        })),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while captured_prompts.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 2. 通常 session.create(parent_session_id) には <prior_conversation_context> が誤注入されない
    let normal_child: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.create",
        Some(json!({
            "workspace_id": ws_rec.workspace_id,
            "driver_id": "mock-fail-once",
            "parent_session_id": parent.session_id,
            "title": "Normal Child Session",
        })),
    )
    .await;
    let _: SessionSendTurnResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": normal_child.session_id,
            "prompt": "plain child prompt",
        })),
    )
    .await;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(3);
    while captured_prompts.lock().unwrap().len() < 2 && tokio::time::Instant::now() < deadline2 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let prompts = captured_prompts.lock().unwrap();
        assert_eq!(prompts[1], "plain child prompt");
        assert!(!prompts[1].contains("<prior_conversation_context>"));
    }

    // 3. session.fork 後の初回 send_turn が失敗しても、再送時に引き継ぎコンテキストが失われない
    let forked: SessionSummary = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.fork",
        Some(json!({
            "source_session_id": parent.session_id,
            "target_driver_id": "mock-fail-once",
            "title": "Forked Retry Session",
        })),
    )
    .await;

    fail_next.store(true, std::sync::atomic::Ordering::Release);
    let (_st_fail, body_fail) = rpc_call_raw(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": forked.session_id,
            "prompt": "first attempt will fail",
        })),
    )
    .await;
    assert!(
        body_fail["error"].is_object(),
        "simulated send_turn failure must return RPC error"
    );

    // 再送は成功し、<prior_conversation_context> が保持されていること
    let _: SessionSendTurnResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": forked.session_id,
            "prompt": "retry attempt succeeds",
        })),
    )
    .await;
    let deadline3 = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline3 {
        let evs: SessionEventsResult = rpc_ok(
            &client,
            daemon.addr,
            Some(&daemon.token),
            &[],
            "session.events",
            Some(json!({ "session_id": forked.session_id })),
        )
        .await;
        if evs
            .events
            .iter()
            .any(|e| matches!(e.event, NormalizedAgentEvent::TurnFinished { .. }))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let prompts = captured_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 3);
        assert!(prompts[2].starts_with("<prior_conversation_context>\n"));
        assert!(prompts[2].contains("parent_secret_marker_xyz"));
        assert!(prompts[2].ends_with("retry attempt succeeds"));
    }

    // 成功後の次ターンには再注入されないこと
    let _: SessionSendTurnResult = rpc_ok(
        &client,
        daemon.addr,
        Some(&daemon.token),
        &[],
        "session.send_turn",
        Some(json!({
            "session_id": forked.session_id,
            "prompt": "turn after retry",
        })),
    )
    .await;
    let deadline4 = tokio::time::Instant::now() + Duration::from_secs(3);
    while captured_prompts.lock().unwrap().len() < 4 && tokio::time::Instant::now() < deadline4 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let prompts = captured_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 4);
        assert_eq!(prompts[3], "turn after retry");
    }

    daemon.request_shutdown();
    daemon.wait().await.expect("daemon shutdown");
}

#[tokio::test]
async fn collect_allowed_remote_origins_skips_443_synthesis_for_non_443_paired_origin_and_keeps_443_compat()
 {
    let tmp = TempDir::new().expect("temp dir");
    let data_dir = tmp.path().join("data");
    let client = Client::new();

    // 1. 非 443 (:8443) でペアリング・Passkey 登録を完了する
    let (daemon1, _secrets1) =
        start_test_daemon(data_dir.clone(), Vec::new(), DaemonOptions::default()).await;

    let rp_id_8443 = "remote-alt.example.ts.net";
    let rp_origin_8443 = "https://remote-alt.example.ts.net:8443";
    let pairing: RemotePairingStartResult = rpc_ok(
        &client,
        daemon1.addr,
        Some(&daemon1.token),
        &[],
        "remote_access.pairing.start",
        Some(json!({
            "rp_origin": rp_origin_8443,
            "device_label_hint": "phone-8443",
        })),
    )
    .await;
    let raw_token = pairing
        .pairing_url
        .split("#pair=")
        .nth(1)
        .expect("pair token");
    let redeem_resp = client
        .post(format!("http://{}/api/auth/pairing/redeem", daemon1.addr))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "remote-alt.example.ts.net:8443")
        .header("x-forwarded-for", "192.0.2.10")
        .header("origin", rp_origin_8443)
        .json(&json!({ "token": raw_token }))
        .send()
        .await
        .expect("redeem");
    assert_eq!(redeem_resp.status(), StatusCode::OK);
    let redeemed: PairingRedeemResponse = redeem_resp.json().await.expect("parse redeem");

    let reg_start_resp = client
        .post(format!(
            "http://{}/api/auth/webauthn/register/start",
            daemon1.addr
        ))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "remote-alt.example.ts.net:8443")
        .header("x-forwarded-for", "192.0.2.10")
        .header("origin", rp_origin_8443)
        .json(&json!({
            "registration_ticket": redeemed.registration_ticket,
            "device_name": "phone-8443",
        }))
        .send()
        .await
        .expect("reg start");
    assert_eq!(reg_start_resp.status(), StatusCode::OK);
    let reg_start: WebAuthnRegisterStartResponse = reg_start_resp.json().await.expect("parse");
    let challenge = reg_start.public_key["challenge"]
        .as_str()
        .expect("challenge");
    let passkey = TestPasskey::generate();
    let cred = passkey.build_registration_credential(challenge, rp_id_8443, rp_origin_8443);

    let reg_finish_resp = client
        .post(format!(
            "http://{}/api/auth/webauthn/register/finish",
            daemon1.addr
        ))
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "remote-alt.example.ts.net:8443")
        .header("x-forwarded-for", "192.0.2.10")
        .header("origin", rp_origin_8443)
        .json(&json!({
            "challenge_id": reg_start.challenge_id,
            "device_name": "phone-8443",
            "credential": cred,
        }))
        .send()
        .await
        .expect("reg finish");
    assert_eq!(reg_finish_resp.status(), StatusCode::OK);

    // 2. 既存 443 のみペアリング済みユーザーの互換確認用に 443 ペアリングも登録する
    let _ = pair_and_register_remote_device(
        &client,
        daemon1.addr,
        &daemon1.token,
        "https://remote-443.example.ts.net",
        "remote-443.example.ts.net",
        "phone-443",
    )
    .await;

    daemon1.request_shutdown();
    daemon1.wait().await.expect("daemon1 shutdown");

    // 3. 再起動後（known_rp_origins 空）に DB から復元される Origin 集合を確認する
    let (daemon2, _secrets2) =
        start_test_daemon(data_dir, Vec::new(), DaemonOptions::default()).await;
    let status: RemoteAccessStatusResult = rpc_ok(
        &client,
        daemon2.addr,
        Some(&daemon2.token),
        &[],
        "remote_access.status",
        None,
    )
    .await;

    assert!(
        status
            .detected_rp_origins
            .contains(&rp_origin_8443.to_owned()),
        "non-443 paired origin must be restored: {:?}",
        status.detected_rp_origins
    );
    assert!(
        !status
            .detected_rp_origins
            .contains(&format!("https://{rp_id_8443}")),
        "must not synthesize portless :443 origin when non-443 pairing exists: {:?}",
        status.detected_rp_origins
    );
    assert!(
        status
            .detected_rp_origins
            .contains(&"https://remote-443.example.ts.net".to_owned()),
        "existing 443 paired origin must remain compatible: {:?}",
        status.detected_rp_origins
    );

    daemon2.request_shutdown();
    daemon2.wait().await.expect("daemon2 shutdown");
}

#[tokio::test]
async fn start_daemon_rejects_port_occupied_by_dummy_listener_with_addr_in_use() {
    let tmp = TempDir::new().expect("temp dir");

    // 1. IPv4 ループバック占有を AddrInUse で拒否する
    let v4_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind dummy ipv4 listener");
    let v4_port = v4_listener.local_addr().expect("v4 addr").port();

    let err = start_daemon_with_options(
        ServerConfig {
            host: "127.0.0.1".to_owned(),
            port: v4_port,
            data_dir: tmp.path().join("data-v4"),
            heartbeat_interval: Duration::from_secs(30),
        },
        Vec::new(),
        DaemonOptions {
            secret_store: Some(Arc::new(InMemorySecretStore::default())),
            ..DaemonOptions::default()
        },
    )
    .await
    .err()
    .expect("must reject occupied ipv4 port");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    drop(v4_listener);

    // 2. IPv6 ループバック ([::1]) 占有時でも 127.0.0.1 明示バインドを AddrInUse で拒否する
    if let Ok(v6_listener) = TcpListener::bind("[::1]:0").await {
        let v6_port = v6_listener.local_addr().expect("v6 addr").port();
        let err = start_daemon_with_options(
            ServerConfig {
                host: "127.0.0.1".to_owned(),
                port: v6_port,
                data_dir: tmp.path().join("data-v6"),
                heartbeat_interval: Duration::from_secs(30),
            },
            Vec::new(),
            DaemonOptions {
                secret_store: Some(Arc::new(InMemorySecretStore::default())),
                ..DaemonOptions::default()
            },
        )
        .await
        .err()
        .expect("must reject port occupied on [::1]");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        drop(v6_listener);
    }
}
