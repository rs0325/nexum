#![forbid(unsafe_code)]
//! 60 秒単回 QR ペアリング・Pure Rust WebAuthn Passkey RP 検証・リモートセッション管理基盤。
//!
//! - 60 秒単回使用 QR ペアリング（URL フラグメント `#pair=<token>`・SVG 生成・レート制限付き引換）
//! - Pure Rust WebAuthn Passkey RP 検証器（ES256 / P-256・CBOR サイズ上限 16 KiB・`signCount` クローン検知）
//! - `__Host-nexum_session` Cookie・CSRF / 転送ヘッダ境界・`RemoteSessionRegistry` による端末失効時即時切断

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::Cursor;
use std::sync::{Arc, Mutex};

use axum::http::header::{CONTENT_TYPE, COOKIE, ORIGIN};
use axum::http::{HeaderMap, Method, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ciborium::Value as CborValue;
use nexum_contracts::{
    ErrorCode, PairingRedeemResponse, PasskeyDeviceRecord, RemotePairingStartResult,
    WebAuthnLoginFinishRequest, WebAuthnLoginStartResponse, WebAuthnRegisterFinishRequest,
    WebAuthnRegisterStartResponse,
};
use nexum_core::id::new_id;
use nexum_storage::{
    NewPairingToken, NewPasskeyCredential, NewRemoteSession, NewWebAuthnChallenge,
    PasskeySignCountUpdate, RemoteSessionRecord, SqliteStorage, StorageError, WebAuthnCeremonyKind,
};
use p256::Sec1Point;
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{Signature, VerifyingKey};
use qrcode::QrCode;
use qrcode::render::svg;
use serde::Deserialize;
use serde_json::{Value as JsonValue, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use url::{Host, Url};

use crate::auth;

/// リモート Passkey 認証セッション Cookie 名（`__Host-` プレフィックスでサブドメイン汚染を防止）。
pub const SESSION_COOKIE_NAME: &str = "__Host-nexum_session";

/// QR ペアリングトークンの有効期限（秒）。
pub const PAIRING_TOKEN_TTL_SECS: u32 = 60;

/// QR ペアリングトークンの有効期限（ミリ秒）。
pub const PAIRING_TOKEN_TTL_MS: u64 = 60_000;

/// 登録チケットの有効期限（ミリ秒）。
pub const REGISTRATION_TICKET_TTL_MS: u64 = 120_000;

/// WebAuthn Challenge の有効期限（ミリ秒）。
pub const WEBAUTHN_CHALLENGE_TTL_MS: u64 = 120_000;

/// リモート Cookie セッションの有効期限（秒: 7 日間）。
pub const REMOTE_SESSION_TTL_SECS: u64 = 604_800;

/// リモート Cookie セッションの有効期限（ミリ秒: 7 日間）。
pub const REMOTE_SESSION_TTL_MS: u64 = REMOTE_SESSION_TTL_SECS * 1_000;

/// `clientDataJSON` の最大許容バイト数（16 KiB）。
pub const MAX_CLIENT_DATA_JSON_BYTES: usize = 16 * 1024;

/// `attestationObject` CBOR の最大許容バイト数（16 KiB）。
pub const MAX_ATTESTATION_OBJECT_BYTES: usize = 16 * 1024;

/// `authenticatorData` の最大許容バイト数（16 KiB）。
pub const MAX_AUTHENTICATOR_DATA_BYTES: usize = 16 * 1024;

/// `credentialId` の最大許容バイト数（W3C WebAuthn 仕様上限）。
pub const MAX_CREDENTIAL_ID_BYTES: usize = 1023;

/// 端末表示名の最大文字数。
pub const MAX_DEVICE_NAME_CHARS: usize = 120;

/// ペアリング引換レート制限の既定最大試行回数（60 秒あたり 10 回）。
pub const DEFAULT_PAIRING_RATE_LIMIT_MAX_ATTEMPTS: u32 = 10;

/// ペアリング引換レート制限の既定スライディングウィンドウ幅（ミリ秒）。
pub const DEFAULT_PAIRING_RATE_LIMIT_WINDOW_MS: u64 = 60_000;

const AUTH_DATA_FLAG_UP: u8 = 0x01;
const AUTH_DATA_FLAG_UV: u8 = 0x04;
const AUTH_DATA_FLAG_AT: u8 = 0x40;
const AUTH_DATA_FLAG_ED: u8 = 0x80;

const RATE_LIMIT_MAX_TRACKED_CLIENTS: usize = 4096;
const RATE_LIMIT_MAX_KEY_BYTES: usize = 128;

/// リモート認証・ペアリング・WebAuthn 検証エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAuthError {
    /// `rp_origin` が仕様違反（非 HTTPS、IP リテラル、userinfo、パス/クエリ/フラグメント付き等）。
    InvalidRpOrigin(String),
    /// 入力パラメータ不正。
    InvalidParams(String),
    /// ペアリングトークンまたは登録チケットの期限切れ・使用済み・不正。
    PairingExpiredOrInvalid(String),
    /// レート制限超過。
    RateLimited { retry_after_ms: u64 },
    /// WebAuthn 登録・認証の検証失敗。
    WebauthnVerificationFailed(String),
    /// `signCount` の巻き戻し・重複によるクローン検知。
    PasskeyCloneDetected { stored: u32, received: u32 },
    /// CSRF / Origin / `Sec-Fetch-Site` / `Content-Type` 違反。
    ForbiddenOrigin(String),
    /// 登録済みの有効 Passkey が 0 件。
    NoRegisteredPasskeys,
    /// 未認証または無効セッション。
    Unauthorized(String),
    /// ストレージ操作エラー。
    Storage(String),
    /// 内部エラー（CSPRNG・QR 生成失敗等）。
    Internal(String),
}

impl RemoteAuthError {
    /// 共有契約の `ErrorCode` へマッピングする。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidRpOrigin(_) | Self::InvalidParams(_) => ErrorCode::InvalidParams,
            Self::PairingExpiredOrInvalid(_) | Self::RateLimited { .. } => {
                ErrorCode::PairingExpiredOrInvalid
            }
            Self::WebauthnVerificationFailed(_) => ErrorCode::WebauthnVerificationFailed,
            Self::PasskeyCloneDetected { .. } => ErrorCode::PasskeyCloneDetected,
            Self::ForbiddenOrigin(_) => ErrorCode::ForbiddenOrigin,
            Self::NoRegisteredPasskeys | Self::Unauthorized(_) => ErrorCode::Unauthorized,
            Self::Storage(_) | Self::Internal(_) => ErrorCode::InternalError,
        }
    }

    /// REST エンドポイント用の HTTP ステータスコードを返す。
    pub fn http_status(&self) -> StatusCode {
        match self {
            Self::InvalidRpOrigin(_) | Self::InvalidParams(_) => StatusCode::BAD_REQUEST,
            Self::PairingExpiredOrInvalid(_)
            | Self::WebauthnVerificationFailed(_)
            | Self::PasskeyCloneDetected { .. }
            | Self::NoRegisteredPasskeys
            | Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::ForbiddenOrigin(_) => StatusCode::FORBIDDEN,
            Self::Storage(_) | Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl fmt::Display for RemoteAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRpOrigin(msg) => write!(f, "invalid rp_origin: {msg}"),
            Self::InvalidParams(msg) => write!(f, "invalid params: {msg}"),
            Self::PairingExpiredOrInvalid(msg) => write!(f, "pairing expired or invalid: {msg}"),
            Self::RateLimited { retry_after_ms } => {
                write!(f, "rate limit exceeded; retry after {retry_after_ms}ms")
            }
            Self::WebauthnVerificationFailed(msg) => {
                write!(f, "webauthn verification failed: {msg}")
            }
            Self::PasskeyCloneDetected { stored, received } => write!(
                f,
                "passkey clone detected: stored sign_count={stored}, received={received}"
            ),
            Self::ForbiddenOrigin(msg) => write!(f, "forbidden origin: {msg}"),
            Self::NoRegisteredPasskeys => write!(f, "no active passkeys registered"),
            Self::Unauthorized(msg) => write!(f, "unauthorized: {msg}"),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
            Self::Internal(msg) => write!(f, "internal error: {msg}"),
        }
    }
}

impl std::error::Error for RemoteAuthError {}

impl From<StorageError> for RemoteAuthError {
    fn from(value: StorageError) -> Self {
        Self::Storage(value.to_string())
    }
}

/// 検証・正規化済みの RP Origin および RP ID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedRpOrigin {
    /// 小文字正規化済みホスト名（IP リテラル不可）。
    pub rp_id: String,
    /// 正規化済み Origin 文字列（`https://<rp_id>[:port]`、末尾スラッシュなし）。
    pub origin: String,
}

/// `rp_origin` を厳密検証して正規化する。
///
/// 必須条件:
/// - 制御文字・空白・`\`・`@` を含まないこと
/// - `https://` スキームのみ許可
/// - userinfo（`user:pass@`）禁止
/// - パス・クエリ・フラグメント禁止（末尾 `/` も不可）
/// - ポート `0` 禁止（既定ポート `:443` は省略形へ正規化）
/// - ホスト名はドメイン名のみ許可（IPv4 / IPv6 リテラル・数値 IP・空ラベル `..` 禁止）
pub fn validate_rp_origin(raw: &str) -> Result<NormalizedRpOrigin, RemoteAuthError> {
    if raw.is_empty() {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin must not be empty".to_owned(),
        ));
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin must not contain whitespace or control characters".to_owned(),
        ));
    }
    if raw.contains('\\') {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin must not contain backslash".to_owned(),
        ));
    }
    if raw.contains('@') {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin must not contain '@' or userinfo".to_owned(),
        ));
    }
    if raw.ends_with('/') {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin must not include a path or trailing slash".to_owned(),
        ));
    }

    let parsed = Url::parse(raw)
        .map_err(|err| RemoteAuthError::InvalidRpOrigin(format!("URL parse failed: {err}")))?;

    if parsed.scheme() != "https" {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin must use https scheme".to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin must not contain userinfo".to_owned(),
        ));
    }
    if parsed.path() != "/" {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin must not contain a path".to_owned(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin must not contain query or fragment".to_owned(),
        ));
    }
    if parsed.port() == Some(0) {
        return Err(RemoteAuthError::InvalidRpOrigin(
            "rp_origin port must not be 0".to_owned(),
        ));
    }

    let rp_id = match parsed.host() {
        Some(Host::Domain(domain)) => {
            let lower = domain.to_ascii_lowercase();
            if lower.is_empty()
                || lower.starts_with('.')
                || lower.ends_with('.')
                || lower.contains("..")
            {
                return Err(RemoteAuthError::InvalidRpOrigin(
                    "rp_origin host is invalid".to_owned(),
                ));
            }
            lower
        }
        Some(Host::Ipv4(_)) | Some(Host::Ipv6(_)) => {
            return Err(RemoteAuthError::InvalidRpOrigin(
                "IP address literals are not allowed as WebAuthn RP ID".to_owned(),
            ));
        }
        None => {
            return Err(RemoteAuthError::InvalidRpOrigin(
                "rp_origin must contain a valid hostname".to_owned(),
            ));
        }
    };

    let origin = match parsed.port() {
        Some(port) => format!("https://{rp_id}:{port}"),
        None => format!("https://{rp_id}"),
    };

    Ok(NormalizedRpOrigin { rp_id, origin })
}

/// `RemoteAuthService` の動作設定。
#[derive(Debug, Clone)]
pub struct RemoteAuthConfig {
    /// WebAuthn Relying Party 表示名（既定: `"Nexum"`、フォーク時は `BrandConfig::app_name` を設定）。
    pub rp_name: String,
    /// ペアリングトークン有効期限（ミリ秒）。
    pub pairing_ttl_ms: u64,
    /// 登録チケット有効期限（ミリ秒）。
    pub registration_ticket_ttl_ms: u64,
    /// WebAuthn Challenge 有効期限（ミリ秒）。
    pub challenge_ttl_ms: u64,
    /// リモート Cookie セッション有効期限（秒）。
    pub session_ttl_secs: u64,
    /// ペアリング引換レート制限のウィンドウ内最大試行回数。
    pub rate_limit_max_attempts: u32,
    /// ペアリング引換レート制限のスライディングウィンドウ幅（ミリ秒）。
    pub rate_limit_window_ms: u64,
}

impl Default for RemoteAuthConfig {
    fn default() -> Self {
        Self {
            rp_name: nexum_core::brand::BrandConfig::load().app_name,
            pairing_ttl_ms: PAIRING_TOKEN_TTL_MS,
            registration_ticket_ttl_ms: REGISTRATION_TICKET_TTL_MS,
            challenge_ttl_ms: WEBAUTHN_CHALLENGE_TTL_MS,
            session_ttl_secs: REMOTE_SESSION_TTL_SECS,
            rate_limit_max_attempts: DEFAULT_PAIRING_RATE_LIMIT_MAX_ATTEMPTS,
            rate_limit_window_ms: DEFAULT_PAIRING_RATE_LIMIT_WINDOW_MS,
        }
    }
}

/// WebAuthn 登録完了結果（`session_cookie_header` は `Debug` でマスク）。
#[derive(Clone, PartialEq, Eq)]
pub struct RegistrationCompletion {
    pub device: PasskeyDeviceRecord,
    pub remote_session_id: String,
    pub session_cookie_header: String,
}

impl fmt::Debug for RegistrationCompletion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistrationCompletion")
            .field("device", &self.device)
            .field("remote_session_id", &self.remote_session_id)
            .field("session_cookie_header", &"[redacted]")
            .finish()
    }
}

/// WebAuthn 認証完了結果（`session_cookie_header` は `Debug` でマスク）。
#[derive(Clone, PartialEq, Eq)]
pub struct LoginCompletion {
    pub device: PasskeyDeviceRecord,
    pub remote_session_id: String,
    pub session_cookie_header: String,
}

impl fmt::Debug for LoginCompletion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginCompletion")
            .field("device", &self.device)
            .field("remote_session_id", &self.remote_session_id)
            .field("session_cookie_header", &"[redacted]")
            .finish()
    }
}

/// スライディングウィンドウ方式のインメモリレート制限器。
#[derive(Debug)]
struct SlidingWindowRateLimiter {
    max_attempts: u32,
    window_ms: u64,
    buckets: Mutex<HashMap<String, VecDeque<u64>>>,
}

impl SlidingWindowRateLimiter {
    fn new(max_attempts: u32, window_ms: u64) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            window_ms: window_ms.max(1),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    fn check_and_record(&self, client_key: &str, now_ms: u64) -> Result<(), RemoteAuthError> {
        let trimmed = client_key.trim();
        let key = if trimmed.is_empty() {
            "anonymous".to_owned()
        } else if trimmed.len() > RATE_LIMIT_MAX_KEY_BYTES {
            format!("sha256:{}", sha256_hex(trimmed.as_bytes()))
        } else {
            trimmed.to_owned()
        };
        let cutoff = now_ms.saturating_sub(self.window_ms);

        let mut guard = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if guard.len() >= RATE_LIMIT_MAX_TRACKED_CLIENTS && !guard.contains_key(&key) {
            guard.retain(|_, timestamps| {
                while timestamps.front().is_some_and(|&ts| ts <= cutoff) {
                    timestamps.pop_front();
                }
                !timestamps.is_empty()
            });
            if guard.len() >= RATE_LIMIT_MAX_TRACKED_CLIENTS {
                return Err(RemoteAuthError::RateLimited {
                    retry_after_ms: self.window_ms,
                });
            }
        }

        let timestamps = guard.entry(key).or_default();
        while timestamps.front().is_some_and(|&ts| ts <= cutoff) {
            timestamps.pop_front();
        }

        if timestamps.len() >= self.max_attempts as usize {
            let oldest = timestamps.front().copied().unwrap_or(now_ms);
            let retry_after_ms = oldest
                .saturating_add(self.window_ms)
                .saturating_sub(now_ms)
                .max(1);
            return Err(RemoteAuthError::RateLimited { retry_after_ms });
        }

        timestamps.push_back(now_ms);
        Ok(())
    }
}

/// 60 秒 QR ペアリング・Pure Rust WebAuthn Passkey RP 検証・リモートセッション発行サービス。
#[derive(Debug, Clone)]
pub struct RemoteAuthService {
    config: RemoteAuthConfig,
    pairing_rate_limiter: Arc<SlidingWindowRateLimiter>,
}

impl Default for RemoteAuthService {
    fn default() -> Self {
        Self::new(RemoteAuthConfig::default())
    }
}

impl RemoteAuthService {
    /// 設定を指定して `RemoteAuthService` を構築する。
    pub fn new(config: RemoteAuthConfig) -> Self {
        let pairing_rate_limiter = Arc::new(SlidingWindowRateLimiter::new(
            config.rate_limit_max_attempts,
            config.rate_limit_window_ms,
        ));
        Self {
            config,
            pairing_rate_limiter,
        }
    }

    /// RP 表示名のみ上書きして構築する。
    pub fn with_rp_name(rp_name: impl Into<String>) -> Self {
        Self::new(RemoteAuthConfig {
            rp_name: rp_name.into(),
            ..RemoteAuthConfig::default()
        })
    }

    /// 60 秒有効・単回使用の QR ペアリングトークンと SVG を生成して永続化する。
    ///
    /// 生トークンは DB に保存せず SHA-256 hex のみを保存する。
    pub async fn start_pairing(
        &self,
        storage: &SqliteStorage,
        rp_origin: &str,
        device_label_hint: Option<String>,
        now_ms: u64,
    ) -> Result<RemotePairingStartResult, RemoteAuthError> {
        let normalized = validate_rp_origin(rp_origin)?;
        let sanitized_hint = sanitize_optional_device_label(device_label_hint.as_deref())?;

        let raw_token = generate_random_b64url_32()?;
        let token_sha256 = sha256_hex(raw_token.as_bytes());
        let pairing_id = new_id("pair");
        let expires_at_ms = now_ms.saturating_add(self.config.pairing_ttl_ms);

        storage
            .create_pairing_token(&NewPairingToken {
                pairing_id: pairing_id.clone(),
                token_sha256,
                rp_id: normalized.rp_id,
                rp_origin: normalized.origin.clone(),
                device_label_hint: sanitized_hint,
                created_at_ms: now_ms,
                expires_at_ms,
            })
            .await?;

        let pairing_url = format!("{}/#pair={raw_token}", normalized.origin);
        let qr = QrCode::new(pairing_url.as_bytes()).map_err(|err| {
            RemoteAuthError::Internal(format!("QR code generation failed: {err}"))
        })?;
        let qr_svg = qr
            .render::<svg::Color>()
            .min_dimensions(200, 200)
            .dark_color(svg::Color("#111827"))
            .light_color(svg::Color("#ffffff"))
            .build();

        let ttl_secs = u32::try_from(self.config.pairing_ttl_ms / 1_000).unwrap_or(u32::MAX);

        Ok(RemotePairingStartResult {
            pairing_id,
            pairing_url,
            qr_svg,
            expires_at_ms,
            ttl_secs,
        })
    }

    /// 60 秒単回ペアリングトークンをレート制限付きで原子消費し、120 秒有効な単回 `registration_ticket` を発行する。
    pub async fn redeem_pairing(
        &self,
        storage: &SqliteStorage,
        token: &str,
        now_ms: u64,
        client_key: &str,
    ) -> Result<PairingRedeemResponse, RemoteAuthError> {
        self.pairing_rate_limiter
            .check_and_record(client_key, now_ms)?;

        let trimmed = token.trim();
        if trimmed.is_empty() || trimmed.len() > 256 {
            return Err(RemoteAuthError::PairingExpiredOrInvalid(
                "pairing token is invalid".to_owned(),
            ));
        }

        let token_sha256 = sha256_hex(trimmed.as_bytes());
        let registration_ticket = generate_random_b64url_32()?;
        let registration_ticket_sha256 = sha256_hex(registration_ticket.as_bytes());

        let record = storage
            .redeem_pairing_token_atomic(
                &token_sha256,
                &registration_ticket_sha256,
                now_ms,
                self.config.registration_ticket_ttl_ms,
            )
            .await?
            .ok_or_else(|| {
                RemoteAuthError::PairingExpiredOrInvalid(
                    "pairing token is expired, already redeemed, or invalid".to_owned(),
                )
            })?;

        let ticket_expires_at_ms = record
            .ticket_expires_at_ms
            .unwrap_or_else(|| now_ms.saturating_add(self.config.registration_ticket_ttl_ms));

        Ok(PairingRedeemResponse {
            pairing_id: record.pairing_id,
            registration_ticket,
            ticket_expires_at_ms,
            device_label_hint: record.device_label_hint,
        })
    }

    /// 登録チケットを原子消費し、WebAuthn Passkey 登録用の `PublicKeyCredentialCreationOptionsJSON` を発行する。
    pub async fn start_registration(
        &self,
        storage: &SqliteStorage,
        registration_ticket: &str,
        device_name: &str,
        now_ms: u64,
    ) -> Result<WebAuthnRegisterStartResponse, RemoteAuthError> {
        let trimmed_ticket = registration_ticket.trim();
        if trimmed_ticket.is_empty() || trimmed_ticket.len() > 256 {
            return Err(RemoteAuthError::PairingExpiredOrInvalid(
                "registration ticket is invalid".to_owned(),
            ));
        }

        // チケット消費前に device_name の長さ・制御文字を検証し、不正入力によるチケット浪費を防ぐ。
        validate_device_name_input(device_name)?;

        let ticket_sha256 = sha256_hex(trimmed_ticket.as_bytes());
        let pairing = storage
            .consume_registration_ticket_atomic(&ticket_sha256, now_ms)
            .await?
            .ok_or_else(|| {
                RemoteAuthError::PairingExpiredOrInvalid(
                    "registration ticket is expired, already consumed, or invalid".to_owned(),
                )
            })?;

        let effective_device_name = resolve_device_name(
            Some(device_name),
            pairing.device_label_hint.as_deref(),
            "Passkey Device",
        )?;

        let challenge_b64url = generate_random_b64url_32()?;
        let user_handle = generate_random_b64url_32()?;
        let challenge_id = new_id("chal");
        let expires_at_ms = now_ms.saturating_add(self.config.challenge_ttl_ms);

        storage
            .create_webauthn_challenge(&NewWebAuthnChallenge {
                challenge_id: challenge_id.clone(),
                ceremony_kind: WebAuthnCeremonyKind::Register,
                challenge_b64url: challenge_b64url.clone(),
                rp_id: pairing.rp_id.clone(),
                rp_origin: pairing.rp_origin.clone(),
                pairing_id: Some(pairing.pairing_id),
                user_handle: user_handle.clone(),
                device_name: Some(effective_device_name.clone()),
                created_at_ms: now_ms,
                expires_at_ms,
            })
            .await?;

        let existing_creds = storage
            .list_active_passkey_credentials(Some(&pairing.rp_id))
            .await?;
        let exclude_credentials: Vec<JsonValue> = existing_creds
            .into_iter()
            .map(|cred| {
                let mut entry = json!({
                    "type": "public-key",
                    "id": cred.credential_id,
                });
                if !cred.transports.is_empty() {
                    entry["transports"] = json!(cred.transports);
                }
                entry
            })
            .collect();

        let opaque_user_label = format!("device-{}", &user_handle[..8]);
        let public_key = json!({
            "rp": {
                "id": pairing.rp_id,
                "name": self.config.rp_name,
            },
            "user": {
                "id": user_handle,
                "name": opaque_user_label,
                "displayName": effective_device_name,
            },
            "challenge": challenge_b64url,
            "pubKeyCredParams": [
                { "type": "public-key", "alg": -7 }
            ],
            "timeout": self.config.challenge_ttl_ms,
            "excludeCredentials": exclude_credentials,
            "authenticatorSelection": {
                "residentKey": "required",
                "requireResidentKey": true,
                "userVerification": "required",
            },
            "attestation": "none",
        });

        Ok(WebAuthnRegisterStartResponse {
            challenge_id,
            public_key,
        })
    }

    /// WebAuthn Passkey 登録応答を検証し、資格情報とリモートセッションを永続化して Cookie ヘッダを返す。
    pub async fn finish_registration(
        &self,
        storage: &SqliteStorage,
        request: &WebAuthnRegisterFinishRequest,
        now_ms: u64,
    ) -> Result<RegistrationCompletion, RemoteAuthError> {
        let payload: RegistrationCredentialPayload =
            serde_json::from_value(request.credential.clone()).map_err(|err| {
                RemoteAuthError::WebauthnVerificationFailed(format!(
                    "malformed registration credential JSON: {err}"
                ))
            })?;

        if payload.cred_type != "public-key" {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "credential type must be 'public-key'".to_owned(),
            ));
        }
        if let Some(raw_id) = &payload.raw_id
            && raw_id != &payload.id
        {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "credential rawId does not match id".to_owned(),
            ));
        }

        let client_data_bytes = decode_b64url_bounded(
            &payload.response.client_data_json,
            MAX_CLIENT_DATA_JSON_BYTES,
            "clientDataJSON",
        )?;
        let client_data: CollectedClientData =
            serde_json::from_slice(&client_data_bytes).map_err(|err| {
                RemoteAuthError::WebauthnVerificationFailed(format!(
                    "invalid clientDataJSON: {err}"
                ))
            })?;

        let challenge_record = storage
            .consume_webauthn_challenge_atomic(
                &client_data.challenge,
                WebAuthnCeremonyKind::Register,
                now_ms,
            )
            .await?
            .ok_or_else(|| {
                RemoteAuthError::WebauthnVerificationFailed(
                    "registration challenge is expired, already consumed, or unknown".to_owned(),
                )
            })?;

        if challenge_record.challenge_id != request.challenge_id {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "challenge_id does not match consumed challenge".to_owned(),
            ));
        }
        if client_data.ty != "webauthn.create" {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "clientDataJSON.type must be 'webauthn.create'".to_owned(),
            ));
        }
        if client_data.cross_origin == Some(true) {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "cross-origin WebAuthn registration is not allowed".to_owned(),
            ));
        }
        if client_data.origin != challenge_record.rp_origin {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "clientDataJSON.origin does not match expected rp_origin".to_owned(),
            ));
        }

        let att_obj_bytes = decode_b64url_bounded(
            &payload.response.attestation_object,
            MAX_ATTESTATION_OBJECT_BYTES,
            "attestationObject",
        )?;
        let auth_data = extract_auth_data_from_attestation_object(&att_obj_bytes)?;
        let attested = verify_registration_auth_data(&auth_data, &challenge_record.rp_id)?;

        let credential_id_b64url = URL_SAFE_NO_PAD.encode(&attested.credential_id);
        if credential_id_b64url != payload.id {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "credential id does not match attestedCredentialData.credentialId".to_owned(),
            ));
        }

        let device_name = resolve_device_name(
            Some(&request.device_name),
            challenge_record.device_name.as_deref(),
            "Passkey Device",
        )?;
        let transports = sanitize_transports(payload.response.transports.unwrap_or_default());

        // セッショントークンの CSPRNG 生成は資格情報永続化前に済ませ、途中失敗の窓を最小化する。
        let prepared_session = self.prepare_remote_session(now_ms)?;

        let device_id = new_id("dev");
        if let Err(err) = storage
            .create_passkey_credential(&NewPasskeyCredential {
                device_id: device_id.clone(),
                credential_id: credential_id_b64url,
                user_handle: challenge_record.user_handle,
                public_key_cose: attested.public_key_cose,
                public_key_sec1: attested.public_key_sec1,
                sign_count: attested.sign_count,
                aaguid: attested.aaguid.clone(),
                transports: transports.clone(),
                device_name: device_name.clone(),
                rp_id: challenge_record.rp_id.clone(),
                created_at_ms: now_ms,
            })
            .await
        {
            return match err {
                StorageError::Conflict(_) => Err(RemoteAuthError::WebauthnVerificationFailed(
                    "passkey credential is already registered".to_owned(),
                )),
                other => Err(other.into()),
            };
        }

        let (remote_session_id, session_cookie_header) = match self
            .persist_remote_session(storage, &device_id, now_ms, prepared_session)
            .await
        {
            Ok(session) => session,
            Err(err) => {
                // セッション作成に失敗した場合は孤立した Passkey 端末を補償失効する。
                let _ = storage
                    .revoke_passkey_device_atomic(&device_id, now_ms)
                    .await;
                return Err(err);
            }
        };

        if let Some(pairing_id) = &challenge_record.pairing_id {
            let _ = storage
                .mark_pairing_completed(pairing_id, &device_id)
                .await?;
        }

        let device = PasskeyDeviceRecord {
            device_id,
            device_name,
            rp_id: challenge_record.rp_id,
            aaguid: attested.aaguid,
            transports,
            created_at_ms: now_ms,
            last_used_at_ms: None,
            revoked_at_ms: None,
            active_session_count: 1,
        };

        Ok(RegistrationCompletion {
            device,
            remote_session_id,
            session_cookie_header,
        })
    }

    /// 登録済み有効 Passkey が 1 件以上ある場合のみ、WebAuthn ログイン用 Challenge を発行する。
    pub async fn start_login(
        &self,
        storage: &SqliteStorage,
        rp_origin: &str,
        now_ms: u64,
    ) -> Result<WebAuthnLoginStartResponse, RemoteAuthError> {
        let normalized = validate_rp_origin(rp_origin)?;
        let active_creds = storage
            .list_active_passkey_credentials(Some(&normalized.rp_id))
            .await?;
        if active_creds.is_empty() {
            return Err(RemoteAuthError::NoRegisteredPasskeys);
        }

        let challenge_b64url = generate_random_b64url_32()?;
        let challenge_id = new_id("chal");
        let expires_at_ms = now_ms.saturating_add(self.config.challenge_ttl_ms);

        storage
            .create_webauthn_challenge(&NewWebAuthnChallenge {
                challenge_id: challenge_id.clone(),
                ceremony_kind: WebAuthnCeremonyKind::Login,
                challenge_b64url: challenge_b64url.clone(),
                rp_id: normalized.rp_id.clone(),
                rp_origin: normalized.origin,
                pairing_id: None,
                user_handle: String::new(),
                device_name: None,
                created_at_ms: now_ms,
                expires_at_ms,
            })
            .await?;

        let allow_credentials: Vec<JsonValue> = active_creds
            .into_iter()
            .map(|cred| {
                let mut entry = json!({
                    "type": "public-key",
                    "id": cred.credential_id,
                });
                if !cred.transports.is_empty() {
                    entry["transports"] = json!(cred.transports);
                }
                entry
            })
            .collect();

        let public_key = json!({
            "challenge": challenge_b64url,
            "timeout": self.config.challenge_ttl_ms,
            "rpId": normalized.rp_id,
            "allowCredentials": allow_credentials,
            "userVerification": "required",
        });

        Ok(WebAuthnLoginStartResponse {
            challenge_id,
            public_key,
        })
    }

    /// WebAuthn Passkey 認証応答を検証し、`signCount` 単調性確認後にリモートセッションを発行する。
    pub async fn finish_login(
        &self,
        storage: &SqliteStorage,
        request: &WebAuthnLoginFinishRequest,
        now_ms: u64,
    ) -> Result<LoginCompletion, RemoteAuthError> {
        let payload: AuthenticationCredentialPayload =
            serde_json::from_value(request.credential.clone()).map_err(|err| {
                RemoteAuthError::WebauthnVerificationFailed(format!(
                    "malformed authentication credential JSON: {err}"
                ))
            })?;

        if payload.cred_type != "public-key" {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "credential type must be 'public-key'".to_owned(),
            ));
        }
        if let Some(raw_id) = &payload.raw_id
            && raw_id != &payload.id
        {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "credential rawId does not match id".to_owned(),
            ));
        }

        let client_data_bytes = decode_b64url_bounded(
            &payload.response.client_data_json,
            MAX_CLIENT_DATA_JSON_BYTES,
            "clientDataJSON",
        )?;
        let client_data: CollectedClientData =
            serde_json::from_slice(&client_data_bytes).map_err(|err| {
                RemoteAuthError::WebauthnVerificationFailed(format!(
                    "invalid clientDataJSON: {err}"
                ))
            })?;

        let challenge_record = storage
            .consume_webauthn_challenge_atomic(
                &client_data.challenge,
                WebAuthnCeremonyKind::Login,
                now_ms,
            )
            .await?
            .ok_or_else(|| {
                RemoteAuthError::WebauthnVerificationFailed(
                    "login challenge is expired, already consumed, or unknown".to_owned(),
                )
            })?;

        if challenge_record.challenge_id != request.challenge_id {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "challenge_id does not match consumed challenge".to_owned(),
            ));
        }
        if client_data.ty != "webauthn.get" {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "clientDataJSON.type must be 'webauthn.get'".to_owned(),
            ));
        }
        if client_data.cross_origin == Some(true) {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "cross-origin WebAuthn authentication is not allowed".to_owned(),
            ));
        }
        if client_data.origin != challenge_record.rp_origin {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "clientDataJSON.origin does not match expected rp_origin".to_owned(),
            ));
        }

        let auth_data = decode_b64url_bounded(
            &payload.response.authenticator_data,
            MAX_AUTHENTICATOR_DATA_BYTES,
            "authenticatorData",
        )?;
        let sign_count = verify_assertion_auth_data(&auth_data, &challenge_record.rp_id)?;

        let cred_record = storage
            .get_passkey_by_credential_id(&payload.id)
            .await?
            .ok_or_else(|| {
                RemoteAuthError::WebauthnVerificationFailed("unknown passkey credential".to_owned())
            })?;

        if cred_record.revoked_at_ms.is_some() {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "passkey credential has been revoked".to_owned(),
            ));
        }
        if cred_record.rp_id != challenge_record.rp_id {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "passkey rp_id mismatch".to_owned(),
            ));
        }
        if let Some(user_handle) = payload
            .response
            .user_handle
            .as_deref()
            .filter(|s| !s.is_empty())
            && !auth::constant_time_eq(user_handle.as_bytes(), cred_record.user_handle.as_bytes())
        {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "userHandle does not match registered credential".to_owned(),
            ));
        }

        let signature_bytes = decode_b64url_bounded(&payload.response.signature, 256, "signature")?;
        let signature = Signature::from_der(&signature_bytes).map_err(|_| {
            RemoteAuthError::WebauthnVerificationFailed(
                "invalid ASN.1 DER ECDSA signature encoding".to_owned(),
            )
        })?;
        let verifying_key =
            VerifyingKey::from_sec1_bytes(&cred_record.public_key_sec1).map_err(|_| {
                RemoteAuthError::WebauthnVerificationFailed(
                    "stored passkey public key is invalid".to_owned(),
                )
            })?;

        let client_data_hash = Sha256::digest(&client_data_bytes);
        let mut signed_data = Vec::with_capacity(auth_data.len() + client_data_hash.len());
        signed_data.extend_from_slice(&auth_data);
        signed_data.extend_from_slice(&client_data_hash);

        verifying_key
            .verify(&signed_data, &signature)
            .map_err(|_| {
                RemoteAuthError::WebauthnVerificationFailed(
                    "ECDSA signature verification failed".to_owned(),
                )
            })?;

        match storage
            .update_passkey_sign_count_and_last_used(&cred_record.device_id, sign_count, now_ms)
            .await?
        {
            PasskeySignCountUpdate::Updated => {}
            PasskeySignCountUpdate::CloneDetected { stored, received } => {
                return Err(RemoteAuthError::PasskeyCloneDetected { stored, received });
            }
            PasskeySignCountUpdate::NotFoundOrRevoked => {
                return Err(RemoteAuthError::WebauthnVerificationFailed(
                    "passkey credential was revoked during verification".to_owned(),
                ));
            }
        }

        let (remote_session_id, session_cookie_header) = self
            .issue_remote_session(storage, &cred_record.device_id, now_ms)
            .await?;

        let active_session_count = storage
            .list_passkey_devices(now_ms)
            .await?
            .into_iter()
            .find(|d| d.device_id == cred_record.device_id)
            .map_or(1, |d| d.active_session_count);

        let device = PasskeyDeviceRecord {
            device_id: cred_record.device_id,
            device_name: cred_record.device_name,
            rp_id: cred_record.rp_id,
            aaguid: cred_record.aaguid,
            transports: cred_record.transports,
            created_at_ms: cred_record.created_at_ms,
            last_used_at_ms: Some(
                cred_record
                    .last_used_at_ms
                    .map_or(now_ms, |prev| prev.max(now_ms)),
            ),
            revoked_at_ms: None,
            active_session_count,
        };

        Ok(LoginCompletion {
            device,
            remote_session_id,
            session_cookie_header,
        })
    }

    /// HTTP `Cookie` ヘッダからリモートセッションを検証し、有効なら `last_seen_at_ms` を更新して返す。
    pub async fn validate_session_from_headers(
        &self,
        storage: &SqliteStorage,
        headers: &HeaderMap,
        now_ms: u64,
    ) -> Result<Option<RemoteSessionRecord>, RemoteAuthError> {
        let Some(raw_token) = extract_session_cookie(headers) else {
            return Ok(None);
        };
        let token_sha256 = sha256_hex(raw_token.as_bytes());
        Ok(storage
            .validate_and_touch_remote_session(&token_sha256, now_ms)
            .await?)
    }

    /// HTTP `Cookie` ヘッダからリモートセッションを検証し、`RemoteSessionRegistry` へ安全に登録する。
    ///
    /// 「DB 検証 → `registry` 登録 → DB 再検証および失効シグナル未発火確認」の順序で実行し、
    /// 検証と登録の間の TOCTOU 窓で端末失効・ログアウトが割り込んだ場合は即座に登録解除して `Ok(None)` を返す。
    pub async fn validate_and_register_session(
        &self,
        storage: &SqliteStorage,
        registry: &RemoteSessionRegistry,
        headers: &HeaderMap,
        now_ms: u64,
    ) -> Result<Option<(RemoteSessionRecord, watch::Receiver<bool>)>, RemoteAuthError> {
        let Some(raw_token) = extract_session_cookie(headers) else {
            return Ok(None);
        };
        let token_sha256 = sha256_hex(raw_token.as_bytes());

        // 1. DB 検証
        let Some(session) = storage
            .validate_and_touch_remote_session(&token_sha256, now_ms)
            .await?
        else {
            return Ok(None);
        };

        // 2. レジストリ登録
        let rx = registry.register_session(&session.device_id, &session.remote_session_id);

        // 3. 失効シグナル未発火確認 + DB 再検証（TOCTOU 閉鎖）
        if *rx.borrow() {
            let _ = registry.unregister_session(&session.remote_session_id);
            return Ok(None);
        }

        let revalidated = match storage
            .validate_and_touch_remote_session(&token_sha256, now_ms)
            .await
        {
            Ok(record) => record,
            Err(err) => {
                let _ = registry.unregister_session(&session.remote_session_id);
                return Err(err.into());
            }
        };

        let Some(confirmed) = revalidated else {
            let _ = registry.unregister_session(&session.remote_session_id);
            return Ok(None);
        };

        if *rx.borrow() {
            let _ = registry.unregister_session(&confirmed.remote_session_id);
            return Ok(None);
        }

        Ok(Some((confirmed, rx)))
    }

    /// ログアウト処理: Cookie に紐づく単一セッションを DB と `RemoteSessionRegistry` の双方で即時失効させ、消去用 `Set-Cookie` ヘッダを返す。
    pub async fn logout_from_headers(
        &self,
        storage: &SqliteStorage,
        registry: &RemoteSessionRegistry,
        headers: &HeaderMap,
        now_ms: u64,
    ) -> Result<(bool, String), RemoteAuthError> {
        let clear_cookie = build_clear_session_cookie();
        let Some(raw_token) = extract_session_cookie(headers) else {
            return Ok((false, clear_cookie));
        };
        let token_sha256 = sha256_hex(raw_token.as_bytes());
        let revoked_session_id = storage
            .revoke_remote_session_by_token_sha256(&token_sha256, now_ms)
            .await?;
        if let Some(session_id) = revoked_session_id {
            let _ = registry.revoke_session(&session_id);
            Ok((true, clear_cookie))
        } else {
            Ok((false, clear_cookie))
        }
    }

    fn prepare_remote_session(
        &self,
        now_ms: u64,
    ) -> Result<PreparedRemoteSession, RemoteAuthError> {
        let remote_session_id = new_id("rsess");
        let raw_session_token = generate_random_b64url_32()?;
        let session_token_sha256 = sha256_hex(raw_session_token.as_bytes());
        let expires_at_ms =
            now_ms.saturating_add(self.config.session_ttl_secs.saturating_mul(1_000));
        Ok(PreparedRemoteSession {
            remote_session_id,
            raw_session_token,
            session_token_sha256,
            expires_at_ms,
        })
    }

    async fn persist_remote_session(
        &self,
        storage: &SqliteStorage,
        device_id: &str,
        now_ms: u64,
        prepared: PreparedRemoteSession,
    ) -> Result<(String, String), RemoteAuthError> {
        storage
            .create_remote_session(&NewRemoteSession {
                remote_session_id: prepared.remote_session_id.clone(),
                session_token_sha256: prepared.session_token_sha256,
                device_id: device_id.to_owned(),
                created_at_ms: now_ms,
                last_seen_at_ms: now_ms,
                expires_at_ms: prepared.expires_at_ms,
            })
            .await?;

        let cookie_header =
            build_session_cookie(&prepared.raw_session_token, self.config.session_ttl_secs);
        Ok((prepared.remote_session_id, cookie_header))
    }

    async fn issue_remote_session(
        &self,
        storage: &SqliteStorage,
        device_id: &str,
        now_ms: u64,
    ) -> Result<(String, String), RemoteAuthError> {
        let prepared = self.prepare_remote_session(now_ms)?;
        self.persist_remote_session(storage, device_id, now_ms, prepared)
            .await
    }
}

struct PreparedRemoteSession {
    remote_session_id: String,
    raw_session_token: String,
    session_token_sha256: String,
    expires_at_ms: u64,
}

// =========================================================================
// Cookie・CSRF・転送ヘッダ境界
// =========================================================================

/// `__Host-nexum_session` の `Set-Cookie` ヘッダ値を構築する。
pub fn build_session_cookie(token: &str, max_age_secs: u64) -> String {
    format!(
        "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age={max_age_secs}"
    )
}

/// `__Host-nexum_session` を即時消去する `Set-Cookie` ヘッダ値（`Max-Age=0`）を構築する。
pub fn build_clear_session_cookie() -> String {
    format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0")
}

/// HTTP `Cookie` ヘッダ群から `__Host-nexum_session` の値を安全に抽出する。
///
/// 全 `Cookie` ヘッダを末尾まで走査し、同名 Cookie の出現回数（空値・不正文字含む）が
/// 厳密に 1 回かつ妥当値のときのみ `Some` を返す（重複出現・非 UTF-8 ヘッダは Fail-Closed で `None`）。
pub fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    let mut occurrences: usize = 0;
    let mut valid_value: Option<String> = None;

    for header_value in headers.get_all(COOKIE) {
        let Ok(raw) = header_value.to_str() else {
            return None;
        };
        for part in raw.split(';') {
            let trimmed = part.trim();
            let Some((name, value)) = trimmed.split_once('=') else {
                continue;
            };
            if name.trim() == SESSION_COOKIE_NAME {
                occurrences = occurrences.saturating_add(1);
                if occurrences > 1 {
                    return None;
                }
                let candidate = value.trim();
                if !candidate.is_empty()
                    && !candidate
                        .bytes()
                        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
                {
                    valid_value = Some(candidate.to_owned());
                }
            }
        }
    }

    if occurrences == 1 { valid_value } else { None }
}

/// リバースプロキシ / Tailscale Serve 転送ヘッダが 1 つでも付与されているかを判定する。
///
/// 1 つでも検知された場合、呼び出し元は `daemon.token` Bearer 自動認証を無条件で無効化し、
/// Passkey セッション Cookie 認証を強制しなければならない。
pub fn has_proxy_forwarding_headers(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        let lower = name.as_str().to_ascii_lowercase();
        lower.starts_with("x-forwarded-")
            || lower == "forwarded"
            || lower.starts_with("tailscale-user-")
            || lower.starts_with("tailscale-")
            || lower == "cf-connecting-ip"
            || lower == "true-client-ip"
            || lower == "x-real-ip"
            || lower == "via"
    })
}

/// リモート Cookie 認証経路向けの CSRF ポリシー。
#[derive(Debug, Clone, Default)]
pub struct CsrfPolicy {
    allowed_origins: Vec<String>,
}

impl CsrfPolicy {
    /// 許可済み RP Origin 一覧から `CsrfPolicy` を構築する。
    pub fn new(allowed_origins: Vec<String>) -> Self {
        Self { allowed_origins }
    }

    /// 許可済み Origin 一覧を参照する。
    pub fn allowed_origins(&self) -> &[String] {
        &self.allowed_origins
    }

    /// リクエストヘッダとメソッドを CSRF ポリシーに対して検証する。
    pub fn validate(
        &self,
        headers: &HeaderMap,
        method: &Method,
        is_websocket_upgrade: bool,
    ) -> Result<(), RemoteAuthError> {
        validate_remote_csrf(headers, method, &self.allowed_origins, is_websocket_upgrade)
    }
}

fn single_header<'a, K>(
    headers: &'a HeaderMap,
    name: K,
    duplicate_msg: &'static str,
) -> Result<Option<&'a axum::http::HeaderValue>, RemoteAuthError>
where
    K: axum::http::header::AsHeaderName,
{
    let mut iter = headers.get_all(name).iter();
    let first = iter.next();
    if iter.next().is_some() {
        return Err(RemoteAuthError::ForbiddenOrigin(duplicate_msg.to_owned()));
    }
    Ok(first)
}

/// リモートリクエストの構造的 CSRF ヘッダ（`Sec-Fetch-Site`・重複/不正 `Origin`・POST 時 `Content-Type`）を検証する。
///
/// `allowed_origins` との照合より前に実行し、クロスサイト要求・ヘッダ重複・不正 `Content-Type` を
/// 常に `403 ForbiddenOrigin` で拒否する。
pub fn validate_remote_csrf_headers(
    headers: &HeaderMap,
    method: &Method,
    is_websocket_upgrade: bool,
) -> Result<(), RemoteAuthError> {
    let origin_header = single_header(headers, ORIGIN, "duplicate Origin header")?;
    let sfs_header = single_header(headers, "sec-fetch-site", "duplicate Sec-Fetch-Site header")?;
    let content_type_header =
        single_header(headers, CONTENT_TYPE, "duplicate Content-Type header")?;

    let is_safe_non_ws =
        !is_websocket_upgrade && (*method == Method::GET || *method == Method::HEAD);

    if let Some(sfs_val) = sfs_header {
        let sfs = sfs_val
            .to_str()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .map_err(|_| {
                RemoteAuthError::ForbiddenOrigin("invalid Sec-Fetch-Site header".to_owned())
            })?;
        let allowed_sfs = match sfs.as_str() {
            "same-origin" => true,
            "none" => is_safe_non_ws,
            _ => false,
        };
        if !allowed_sfs {
            return Err(RemoteAuthError::ForbiddenOrigin(
                "Sec-Fetch-Site header is not permitted".to_owned(),
            ));
        }
    }

    if let Some(origin_val) = origin_header {
        origin_val
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RemoteAuthError::ForbiddenOrigin("invalid Origin header".to_owned()))?;
    }

    if !is_websocket_upgrade && *method == Method::POST {
        let content_type = content_type_header
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                RemoteAuthError::ForbiddenOrigin(
                    "POST request requires Content-Type: application/json".to_owned(),
                )
            })?;
        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if media_type != "application/json" {
            return Err(RemoteAuthError::ForbiddenOrigin(
                "unsupported Content-Type for remote POST".to_owned(),
            ));
        }
    }

    Ok(())
}

/// リモート Cookie 認証経路向けの CSRF 多重防御検証。
///
/// 1. `Origin` / `Sec-Fetch-Site` / `Content-Type` のいずれかが 2 件以上存在する場合は無条件で拒否する。
/// 2. `Sec-Fetch-Site` が存在する場合、`same-origin` のみ全メソッド許可、`none` は非 WS の `GET`/`HEAD` のみ許可し、
///    `cross-site` / `same-site` / 不明値は拒否する。
/// 3. `Origin` ヘッダ検証:
///    - 状態変更メソッド（`GET`/`HEAD` 以外）および WebSocket Upgrade では `Origin` 必須とし、`allowed_origins` と完全一致させる。
///    - 非 WS の `GET`/`HEAD` では、`Origin` が存在すれば `allowed_origins` と完全一致させる。
///      `Origin` が省略されている場合は同一オリジン検証として `Sec-Fetch-Site` が `same-origin` または `none` であることを必須とする。
/// 4. 非 WebSocket の `POST` では `Content-Type: application/json`（パラメータ許容）を強制する。
pub fn validate_remote_csrf(
    headers: &HeaderMap,
    method: &Method,
    allowed_origins: &[String],
    is_websocket_upgrade: bool,
) -> Result<(), RemoteAuthError> {
    let origin_header = single_header(headers, ORIGIN, "duplicate Origin header")?;
    let sfs_header = single_header(headers, "sec-fetch-site", "duplicate Sec-Fetch-Site header")?;
    let content_type_header =
        single_header(headers, CONTENT_TYPE, "duplicate Content-Type header")?;

    let is_safe_non_ws =
        !is_websocket_upgrade && (*method == Method::GET || *method == Method::HEAD);

    let mut has_valid_sfs = false;
    if let Some(sfs_val) = sfs_header {
        let sfs = sfs_val
            .to_str()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .map_err(|_| {
                RemoteAuthError::ForbiddenOrigin("invalid Sec-Fetch-Site header".to_owned())
            })?;
        let allowed_sfs = match sfs.as_str() {
            "same-origin" => true,
            "none" => is_safe_non_ws,
            _ => false,
        };
        if !allowed_sfs {
            return Err(RemoteAuthError::ForbiddenOrigin(
                "Sec-Fetch-Site header is not permitted".to_owned(),
            ));
        }
        has_valid_sfs = true;
    }

    match origin_header {
        Some(origin_val) => {
            let origin = origin_val
                .to_str()
                .ok()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    RemoteAuthError::ForbiddenOrigin("invalid Origin header".to_owned())
                })?;
            if !allowed_origins.iter().any(|allowed| allowed == origin) {
                return Err(RemoteAuthError::ForbiddenOrigin(
                    "Origin header does not match allowed RP origins".to_owned(),
                ));
            }
        }
        None => {
            if !is_safe_non_ws {
                return Err(RemoteAuthError::ForbiddenOrigin(
                    "missing Origin header for remote request".to_owned(),
                ));
            }
            if !has_valid_sfs {
                return Err(RemoteAuthError::ForbiddenOrigin(
                    "missing Origin or Sec-Fetch-Site header for remote request".to_owned(),
                ));
            }
        }
    }

    if !is_websocket_upgrade && *method == Method::POST {
        let content_type = content_type_header
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                RemoteAuthError::ForbiddenOrigin(
                    "POST request requires Content-Type: application/json".to_owned(),
                )
            })?;
        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if media_type != "application/json" {
            return Err(RemoteAuthError::ForbiddenOrigin(
                "unsupported Content-Type for remote POST".to_owned(),
            ));
        }
    }

    Ok(())
}

// =========================================================================
// RemoteSessionRegistry & 端末一括失効連動
// =========================================================================

#[derive(Debug, Default)]
struct RegistryInner {
    device_sessions: HashMap<String, HashSet<String>>,
    /// `remote_session_id -> (device_id, revoke_tx, active_connection_ref_count)`
    sessions: HashMap<String, (String, watch::Sender<bool>, usize)>,
}

/// アクティブなリモートセッションの WS / PTY WS 即時切断用インメモリレジストリ。
#[derive(Debug, Clone, Default)]
pub struct RemoteSessionRegistry {
    inner: Arc<Mutex<RegistryInner>>,
}

impl RemoteSessionRegistry {
    /// 空の `RemoteSessionRegistry` を作成する。
    pub fn new() -> Self {
        Self::default()
    }

    /// リモートセッションを登録し、失効通知を受信する `watch::Receiver<bool>` を返す。
    ///
    /// 同一 `remote_session_id` で複数 WS（イベント WS・PTY WS・複数タブ）が同時接続した場合、
    /// 既存の `watch::Sender<bool>` を上書きせず `tx.subscribe()` と参照カウンタ加算で共有する。
    pub fn register_session(
        &self,
        device_id: impl Into<String>,
        remote_session_id: impl Into<String>,
    ) -> watch::Receiver<bool> {
        let device_id = device_id.into();
        let remote_session_id = remote_session_id.into();

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some((existing_device, tx, ref_count)) = guard.sessions.get_mut(&remote_session_id) {
            if *existing_device == device_id {
                *ref_count = ref_count.saturating_add(1);
                return tx.subscribe();
            }
            // 万一異なる端末 ID で同一セッション ID が再登録された場合は旧端末インデックスから除去する。
            let prev_device = existing_device.clone();
            guard.sessions.remove(&remote_session_id);
            if let Some(set) = guard.device_sessions.get_mut(&prev_device) {
                set.remove(&remote_session_id);
                if set.is_empty() {
                    guard.device_sessions.remove(&prev_device);
                }
            }
        }

        let (tx, rx) = watch::channel(false);
        guard
            .device_sessions
            .entry(device_id.clone())
            .or_default()
            .insert(remote_session_id.clone());
        guard.sessions.insert(remote_session_id, (device_id, tx, 1));

        rx
    }

    /// 通常切断時にセッション接続参照を 1 件解除する（失効シグナルは発火しない）。
    ///
    /// 参照カウンタが 0 になったときのみセッションエントリと空の `device_sessions` セットを回収する。
    pub fn unregister_session(&self, remote_session_id: &str) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let should_remove = match guard.sessions.get_mut(remote_session_id) {
            Some((_, _, ref_count)) => {
                *ref_count = ref_count.saturating_sub(1);
                *ref_count == 0
            }
            None => return false,
        };

        if should_remove
            && let Some((device_id, _, _)) = guard.sessions.remove(remote_session_id)
            && let Some(set) = guard.device_sessions.get_mut(&device_id)
        {
            set.remove(remote_session_id);
            if set.is_empty() {
                guard.device_sessions.remove(&device_id);
            }
        }
        true
    }

    /// 指定端末に紐づく全リモートセッションへ `true` を即時通知して登録解除し、通知件数を返す。
    pub fn revoke_device(&self, device_id: &str) -> u32 {
        let senders: Vec<watch::Sender<bool>> = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(session_ids) = guard.device_sessions.remove(device_id) else {
                return 0;
            };
            let mut out = Vec::with_capacity(session_ids.len());
            for session_id in session_ids {
                if let Some((_, tx, _)) = guard.sessions.remove(&session_id) {
                    out.push(tx);
                }
            }
            out
        };

        let mut fired: u32 = 0;
        for tx in senders {
            let _ = tx.send(true);
            fired = fired.saturating_add(1);
        }
        fired
    }

    /// 単一のリモートセッションへ `true` を即時通知して登録解除する（ログアウト時）。
    pub fn revoke_session(&self, remote_session_id: &str) -> bool {
        let sender = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some((device_id, tx, _)) = guard.sessions.remove(remote_session_id) else {
                return false;
            };
            if let Some(set) = guard.device_sessions.get_mut(&device_id) {
                set.remove(remote_session_id);
                if set.is_empty() {
                    guard.device_sessions.remove(&device_id);
                }
            }
            tx
        };

        let _ = sender.send(true);
        true
    }

    /// 指定端末に現在登録されているアクティブセッション数を返す。
    pub fn active_session_count(&self, device_id: &str) -> u32 {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .device_sessions
            .get(device_id)
            .map_or(0, |set| u32::try_from(set.len()).unwrap_or(u32::MAX))
    }
}

/// 端末一括失効（DB 原子的失効 + `RemoteSessionRegistry` 即時切断）の実行結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeDeviceFullOutcome {
    pub revoked: bool,
    pub disconnected_sessions: u32,
    pub removed_subscription_ids: Vec<String>,
}

/// 端末失効・全リモートセッション無効化・紐づく Push 購読削除および開いている WS への即時切断シグナル発火を連動実行する。
pub async fn revoke_device_full(
    storage: &SqliteStorage,
    registry: &RemoteSessionRegistry,
    device_id: &str,
    now_ms: u64,
) -> Result<RevokeDeviceFullOutcome, RemoteAuthError> {
    let db_outcome = storage
        .revoke_passkey_device_atomic(device_id, now_ms)
        .await?;
    let disconnected_sessions = registry.revoke_device(device_id);
    Ok(RevokeDeviceFullOutcome {
        revoked: db_outcome.revoked,
        disconnected_sessions,
        removed_subscription_ids: db_outcome.removed_subscription_ids,
    })
}

// =========================================================================
// WebAuthn 内部パーサ・検証ヘルパー
// =========================================================================

#[derive(Deserialize)]
struct RegistrationCredentialPayload {
    id: String,
    #[serde(rename = "rawId")]
    raw_id: Option<String>,
    #[serde(rename = "type")]
    cred_type: String,
    response: RegistrationResponsePayload,
}

#[derive(Deserialize)]
struct RegistrationResponsePayload {
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    #[serde(rename = "attestationObject")]
    attestation_object: String,
    transports: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct AuthenticationCredentialPayload {
    id: String,
    #[serde(rename = "rawId")]
    raw_id: Option<String>,
    #[serde(rename = "type")]
    cred_type: String,
    response: AuthenticationResponsePayload,
}

#[derive(Deserialize)]
struct AuthenticationResponsePayload {
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    #[serde(rename = "authenticatorData")]
    authenticator_data: String,
    signature: String,
    #[serde(rename = "userHandle")]
    user_handle: Option<String>,
}

#[derive(Deserialize)]
struct CollectedClientData {
    #[serde(rename = "type")]
    ty: String,
    challenge: String,
    origin: String,
    #[serde(rename = "crossOrigin")]
    cross_origin: Option<bool>,
}

struct VerifiedAttestedCredential {
    sign_count: u32,
    aaguid: String,
    credential_id: Vec<u8>,
    public_key_cose: Vec<u8>,
    public_key_sec1: Vec<u8>,
}

fn generate_random_b64url_32() -> Result<String, RemoteAuthError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|err| RemoteAuthError::Internal(format!("CSPRNG failed: {err}")))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn decode_b64url_bounded(
    encoded: &str,
    max_decoded_bytes: usize,
    field_name: &str,
) -> Result<Vec<u8>, RemoteAuthError> {
    // base64url は 3 バイトを 4 文字に符号化するため、符号化長で事前に上限遮断する。
    let max_encoded_len = max_decoded_bytes
        .saturating_mul(4)
        .div_ceil(3)
        .saturating_add(4);
    if encoded.len() > max_encoded_len {
        return Err(RemoteAuthError::WebauthnVerificationFailed(format!(
            "{field_name} exceeds maximum allowed size ({max_decoded_bytes} bytes)"
        )));
    }
    let decoded = URL_SAFE_NO_PAD.decode(encoded.as_bytes()).map_err(|_| {
        RemoteAuthError::WebauthnVerificationFailed(format!(
            "{field_name} is not valid base64url (no padding)"
        ))
    })?;
    if decoded.len() > max_decoded_bytes {
        return Err(RemoteAuthError::WebauthnVerificationFailed(format!(
            "{field_name} exceeds maximum allowed size ({max_decoded_bytes} bytes)"
        )));
    }
    Ok(decoded)
}

fn extract_auth_data_from_attestation_object(
    att_obj_bytes: &[u8],
) -> Result<Vec<u8>, RemoteAuthError> {
    if att_obj_bytes.len() > MAX_ATTESTATION_OBJECT_BYTES {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "attestationObject exceeds maximum allowed size".to_owned(),
        ));
    }

    let mut cursor = Cursor::new(att_obj_bytes);
    let root: CborValue = ciborium::from_reader(&mut cursor).map_err(|err| {
        RemoteAuthError::WebauthnVerificationFailed(format!(
            "failed to parse attestationObject CBOR: {err}"
        ))
    })?;
    if cursor.position() as usize != att_obj_bytes.len() {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "attestationObject contains trailing bytes".to_owned(),
        ));
    }

    let entries = root.into_map().map_err(|_| {
        RemoteAuthError::WebauthnVerificationFailed(
            "attestationObject must be a CBOR map".to_owned(),
        )
    })?;

    let mut seen_keys: HashSet<String> = HashSet::with_capacity(entries.len());
    let mut auth_data_opt: Option<Vec<u8>> = None;

    for (key, value) in entries {
        let CborValue::Text(k) = key else {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "attestationObject map keys must be text strings".to_owned(),
            ));
        };
        if !seen_keys.insert(k.clone()) {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "attestationObject contains duplicate map key".to_owned(),
            ));
        }
        if k == "authData" {
            let auth_data = value.into_bytes().map_err(|_| {
                RemoteAuthError::WebauthnVerificationFailed(
                    "attestationObject.authData must be CBOR bytes".to_owned(),
                )
            })?;
            if auth_data.len() > MAX_AUTHENTICATOR_DATA_BYTES {
                return Err(RemoteAuthError::WebauthnVerificationFailed(
                    "authData exceeds maximum allowed size".to_owned(),
                ));
            }
            auth_data_opt = Some(auth_data);
        }
    }

    auth_data_opt.ok_or_else(|| {
        RemoteAuthError::WebauthnVerificationFailed(
            "attestationObject is missing authData".to_owned(),
        )
    })
}

fn validate_cbor_extensions(slice: &[u8]) -> Result<(), RemoteAuthError> {
    if slice.is_empty() {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "ED flag is set but authenticatorData extensions are missing".to_owned(),
        ));
    }
    let mut cursor = Cursor::new(slice);
    let value: CborValue = ciborium::from_reader(&mut cursor).map_err(|err| {
        RemoteAuthError::WebauthnVerificationFailed(format!(
            "failed to parse authenticatorData extensions CBOR: {err}"
        ))
    })?;
    if cursor.position() as usize != slice.len() {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "authenticatorData extensions contain trailing bytes".to_owned(),
        ));
    }
    let entries = value.into_map().map_err(|_| {
        RemoteAuthError::WebauthnVerificationFailed(
            "authenticatorData extensions must be a CBOR map".to_owned(),
        )
    })?;
    let mut seen_keys: HashSet<String> = HashSet::with_capacity(entries.len());
    for (key, _) in entries {
        let CborValue::Text(k) = key else {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "authenticatorData extensions map keys must be text strings".to_owned(),
            ));
        };
        if !seen_keys.insert(k) {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "authenticatorData extensions contain duplicate map key".to_owned(),
            ));
        }
    }
    Ok(())
}

fn verify_rp_id_hash(auth_data: &[u8], rp_id: &str) -> Result<(), RemoteAuthError> {
    if auth_data.len() < 37 {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "authenticatorData is shorter than 37 bytes".to_owned(),
        ));
    }
    let expected = Sha256::digest(rp_id.as_bytes());
    if !auth::constant_time_eq(&auth_data[..32], &expected) {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "rpIdHash mismatch".to_owned(),
        ));
    }
    Ok(())
}

fn verify_registration_auth_data(
    auth_data: &[u8],
    rp_id: &str,
) -> Result<VerifiedAttestedCredential, RemoteAuthError> {
    verify_rp_id_hash(auth_data, rp_id)?;

    let flags = auth_data[32];
    if (flags & AUTH_DATA_FLAG_UP) == 0 {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "UP flag is not set in authenticatorData".to_owned(),
        ));
    }
    if (flags & AUTH_DATA_FLAG_UV) == 0 {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "UV flag is not set in authenticatorData".to_owned(),
        ));
    }
    if (flags & AUTH_DATA_FLAG_AT) == 0 {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "AT flag is not set in registration authenticatorData".to_owned(),
        ));
    }

    let sign_count =
        u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]);
    if auth_data.len() < 55 {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "attestedCredentialData is truncated".to_owned(),
        ));
    }

    let aaguid = format_aaguid(&auth_data[37..53]);
    let cred_id_len = usize::from(u16::from_be_bytes([auth_data[53], auth_data[54]]));
    if cred_id_len == 0 || cred_id_len > MAX_CREDENTIAL_ID_BYTES {
        return Err(RemoteAuthError::WebauthnVerificationFailed(format!(
            "invalid credentialId length: {cred_id_len}"
        )));
    }
    let cred_id_end = 55usize.saturating_add(cred_id_len);
    if auth_data.len() <= cred_id_end {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "attestedCredentialData is missing credentialPublicKey".to_owned(),
        ));
    }

    let credential_id = auth_data[55..cred_id_end].to_vec();
    let cose_slice = &auth_data[cred_id_end..];
    let mut cursor = Cursor::new(cose_slice);
    let cose_value: CborValue = ciborium::from_reader(&mut cursor).map_err(|err| {
        RemoteAuthError::WebauthnVerificationFailed(format!("failed to parse COSE_Key CBOR: {err}"))
    })?;
    let consumed = cursor.position() as usize;
    let has_extensions = (flags & AUTH_DATA_FLAG_ED) != 0;
    if has_extensions {
        validate_cbor_extensions(&cose_slice[consumed..])?;
    } else if consumed != cose_slice.len() {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "unexpected trailing bytes after credentialPublicKey".to_owned(),
        ));
    }

    let public_key_cose = cose_slice[..consumed].to_vec();
    let public_key_sec1 = extract_and_verify_p256_cose_key(cose_value)?;

    Ok(VerifiedAttestedCredential {
        sign_count,
        aaguid,
        credential_id,
        public_key_cose,
        public_key_sec1,
    })
}

fn verify_assertion_auth_data(auth_data: &[u8], rp_id: &str) -> Result<u32, RemoteAuthError> {
    verify_rp_id_hash(auth_data, rp_id)?;

    let flags = auth_data[32];
    if (flags & AUTH_DATA_FLAG_UP) == 0 {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "UP flag is not set in assertion authenticatorData".to_owned(),
        ));
    }
    if (flags & AUTH_DATA_FLAG_UV) == 0 {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "UV flag is not set in assertion authenticatorData".to_owned(),
        ));
    }
    if (flags & AUTH_DATA_FLAG_AT) != 0 {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "AT flag must not be set in assertion authenticatorData".to_owned(),
        ));
    }

    let has_extensions = (flags & AUTH_DATA_FLAG_ED) != 0;
    if has_extensions {
        validate_cbor_extensions(&auth_data[37..])?;
    } else if auth_data.len() != 37 {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "unexpected trailing bytes in assertion authenticatorData".to_owned(),
        ));
    }

    Ok(u32::from_be_bytes([
        auth_data[33],
        auth_data[34],
        auth_data[35],
        auth_data[36],
    ]))
}

fn extract_and_verify_p256_cose_key(cose_value: CborValue) -> Result<Vec<u8>, RemoteAuthError> {
    let entries = cose_value.into_map().map_err(|_| {
        RemoteAuthError::WebauthnVerificationFailed("COSE_Key must be a CBOR map".to_owned())
    })?;

    let mut seen_labels: HashSet<i128> = HashSet::with_capacity(entries.len());
    let mut kty: Option<i128> = None;
    let mut alg: Option<i128> = None;
    let mut crv: Option<i128> = None;
    let mut x_coord: Option<Vec<u8>> = None;
    let mut y_coord: Option<Vec<u8>> = None;

    for (key, value) in entries {
        let CborValue::Integer(int_key) = key else {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "COSE_Key map keys must be integers".to_owned(),
            ));
        };
        let label: i128 = int_key.into();
        if !seen_labels.insert(label) {
            return Err(RemoteAuthError::WebauthnVerificationFailed(
                "COSE_Key contains duplicate map key".to_owned(),
            ));
        }
        match label {
            1 => {
                let CborValue::Integer(v) = value else {
                    return Err(RemoteAuthError::WebauthnVerificationFailed(
                        "COSE_Key kty must be integer".to_owned(),
                    ));
                };
                kty = Some(v.into());
            }
            3 => {
                let CborValue::Integer(v) = value else {
                    return Err(RemoteAuthError::WebauthnVerificationFailed(
                        "COSE_Key alg must be integer".to_owned(),
                    ));
                };
                alg = Some(v.into());
            }
            -1 => {
                let CborValue::Integer(v) = value else {
                    return Err(RemoteAuthError::WebauthnVerificationFailed(
                        "COSE_Key crv must be integer".to_owned(),
                    ));
                };
                crv = Some(v.into());
            }
            -2 => {
                let bytes = value.into_bytes().map_err(|_| {
                    RemoteAuthError::WebauthnVerificationFailed(
                        "COSE_Key x coordinate must be bytes".to_owned(),
                    )
                })?;
                x_coord = Some(bytes);
            }
            -3 => {
                let bytes = value.into_bytes().map_err(|_| {
                    RemoteAuthError::WebauthnVerificationFailed(
                        "COSE_Key y coordinate must be bytes".to_owned(),
                    )
                })?;
                y_coord = Some(bytes);
            }
            _ => {}
        }
    }

    if kty != Some(2) {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "COSE_Key kty must be 2 (EC2)".to_owned(),
        ));
    }
    if alg != Some(-7) {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "COSE_Key alg must be -7 (ES256)".to_owned(),
        ));
    }
    if crv != Some(1) {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "COSE_Key crv must be 1 (P-256)".to_owned(),
        ));
    }

    let x_bytes: [u8; 32] = x_coord.and_then(|v| v.try_into().ok()).ok_or_else(|| {
        RemoteAuthError::WebauthnVerificationFailed(
            "COSE_Key x coordinate must be exactly 32 bytes".to_owned(),
        )
    })?;
    let y_bytes: [u8; 32] = y_coord.and_then(|v| v.try_into().ok()).ok_or_else(|| {
        RemoteAuthError::WebauthnVerificationFailed(
            "COSE_Key y coordinate must be exactly 32 bytes".to_owned(),
        )
    })?;

    let point = Sec1Point::from_affine_coordinates(&x_bytes.into(), &y_bytes.into(), false);
    if point.is_identity() {
        return Err(RemoteAuthError::WebauthnVerificationFailed(
            "COSE_Key point must not be the point at infinity".to_owned(),
        ));
    }

    let sec1_bytes = point.as_bytes();
    let _public_key = p256::PublicKey::from_sec1_bytes(sec1_bytes).map_err(|_| {
        RemoteAuthError::WebauthnVerificationFailed(
            "COSE_Key coordinates do not lie on the P-256 curve".to_owned(),
        )
    })?;

    Ok(sec1_bytes.to_vec())
}

fn format_aaguid(bytes: &[u8]) -> String {
    let hex_str = hex::encode(bytes);
    if hex_str.len() == 32 {
        format!(
            "{}-{}-{}-{}-{}",
            &hex_str[0..8],
            &hex_str[8..12],
            &hex_str[12..16],
            &hex_str[16..20],
            &hex_str[20..32]
        )
    } else {
        hex_str
    }
}

fn sanitize_optional_device_label(raw: Option<&str>) -> Result<Option<String>, RemoteAuthError> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_DEVICE_NAME_CHARS {
        return Err(RemoteAuthError::InvalidParams(format!(
            "device_label_hint exceeds {MAX_DEVICE_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(RemoteAuthError::InvalidParams(
            "device_label_hint must not contain control characters".to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn validate_device_name_input(raw: &str) -> Result<(), RemoteAuthError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.chars().count() > MAX_DEVICE_NAME_CHARS {
        return Err(RemoteAuthError::InvalidParams(format!(
            "device_name exceeds {MAX_DEVICE_NAME_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(RemoteAuthError::InvalidParams(
            "device_name must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

fn resolve_device_name(
    primary: Option<&str>,
    fallback: Option<&str>,
    default_name: &str,
) -> Result<String, RemoteAuthError> {
    for raw in [primary, fallback].into_iter().flatten() {
        validate_device_name_input(raw)?;
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    Ok(default_name.to_owned())
}

fn sanitize_transports(transports: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for raw in transports {
        let lower = raw.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "usb" | "nfc" | "ble" | "smart-card" | "hybrid" | "internal"
        ) && !out.contains(&lower)
        {
            out.push(lower);
        }
    }
    out
}
