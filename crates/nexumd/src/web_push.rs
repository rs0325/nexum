#![forbid(unsafe_code)]
//! 自己完結 VAPID Web Push (RFC 8291/8292) 暗号化送信・410 自動削除・安全ペイロード変換・補助 Webhook 配信基盤。

use std::fmt;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::Aead;
use aes_gcm::{Aes128Gcm, KeyInit, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use nexum_contracts::{
    AttentionItem, AttentionKind, ErrorCode, PushSubscribeParams, PushTestParams, PushTestResult,
    WebhookKind,
};
use nexum_core::brand::BrandConfig;
use nexum_core::id::unix_time_ms;
use nexum_core::secrets::{SecretStore, SecretStoreError, SecretString};
use nexum_core::security::{
    SecurityError, validate_outbound_https_url, validate_resolved_ip_not_private,
};
use nexum_storage::{
    PushVapidMetaRecord, SqliteStorage, StorageError, StoredPushSubscription, StoredPushWebhook,
};
use p256::ecdh::diffie_hellman;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{PublicKey, SecretKey};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::{OnceCell, Semaphore, mpsc};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use url::Url;

use crate::auth::write_atomic_file;

/// `SecretStore` に保存する VAPID 秘密鍵の既定（レガシー）キー名（`validate_provider_id` 準拠）。
pub const VAPID_SECRET_STORE_KEY: &str = "push_vapid_private_key_b64url";

/// `owner_daemon_id` ごとに分離された `SecretStore` 用 VAPID 秘密鍵キー名を生成する。
///
/// 異なる `--data-dir` / デーモンインスタンス間で単一キーが衝突する問題や、
/// macOS Keychain での異バイナリ ACL ブロックを防ぐため、SHA-256 先頭 8 バイトの
/// hex（16 文字）を用いて `validate_provider_id` 準拠のキー名を生成する。
pub fn vapid_secret_store_key_for_daemon(owner_daemon_id: &str) -> String {
    let digest = Sha256::digest(owner_daemon_id.as_bytes());
    let hex16 = hex::encode(&digest[..8]);
    format!("vapid_key_{hex16}")
}

/// OS キーリング不可環境での VAPID 秘密鍵フォールバックファイル名。
pub const VAPID_FALLBACK_KEY_FILE: &str = "vapid_private.key";

/// `BrandConfig` の `cli_name` から既定の VAPID `sub` クレーム値を生成する。
pub fn default_vapid_subject() -> String {
    let brand = BrandConfig::load();
    format!("mailto:push@{}.local", brand.cli_name)
}

/// 1 回の通知ディスパッチあたりの最大同時送信数。
const MAX_CONCURRENT_DELIVERIES: usize = 8;

/// RFC 8292 VAPID JWT の最大有効期限（12 時間）。
pub const MAX_VAPID_JWT_TTL_SECS: u64 = 12 * 60 * 60;

/// RFC 8291 単一レコードサイズ（4096 バイト）。
pub const AES128GCM_RECORD_SIZE: u32 = 4096;

/// RFC 8291 単一レコードに格納可能な最大平文長（4096 - 16B tag - 1B delimiter）。
pub const MAX_AES128GCM_PLAINTEXT_BYTES: usize = 4079;

/// 外向き Push / Webhook HTTP リクエストの既定タイムアウト（5 秒）。
pub const DEFAULT_PUSH_HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// バックグラウンドディスパッチャの境界付きキュー容量。
pub const DEFAULT_DISPATCH_QUEUE_CAPACITY: usize = 256;

/// 通知本文の最大文字数（UTF-8 文字境界安全切り詰め）。
const MAX_SAFE_BODY_CHARS: usize = 80;

/// Web Push 購読の自動削除通知コールバック（`(subscription_id, reason)`）。
pub type SubscriptionRemovedCallback = Arc<dyn Fn(String, String) + Send + Sync>;

/// Web Push / Webhook 基盤のエラー型。
#[derive(Debug)]
pub enum PushError {
    Crypto(String),
    InvalidInput(String),
    SsrfBlocked(String),
    SecretStore(SecretStoreError),
    Storage(String),
    HttpClient(String),
    Io(String),
    NotFound(String),
}

impl PushError {
    /// JSON-RPC 構造化エラーコードへ写像する。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidInput(_) => ErrorCode::InvalidParams,
            Self::SsrfBlocked(_) => ErrorCode::SsrfBlocked,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::SecretStore(SecretStoreError::BackendUnavailable(_)) => {
                ErrorCode::SecretStoreUnavailable
            }
            Self::SecretStore(SecretStoreError::NotFound(_)) => ErrorCode::SecretNotConfigured,
            Self::SecretStore(SecretStoreError::InvalidProviderId(_)) => ErrorCode::InvalidParams,
            Self::SecretStore(SecretStoreError::Internal(_)) => ErrorCode::InternalError,
            Self::Storage(_) => ErrorCode::DbOperationFailed,
            Self::Crypto(_) | Self::HttpClient(_) | Self::Io(_) => ErrorCode::InternalError,
        }
    }
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Crypto(msg) => write!(f, "push crypto error: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid push input: {msg}"),
            Self::SsrfBlocked(msg) => write!(f, "outbound URL blocked by SSRF policy: {msg}"),
            Self::SecretStore(err) => write!(f, "secret store error: {err}"),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
            Self::HttpClient(msg) => write!(f, "http client error: {msg}"),
            Self::Io(msg) => write!(f, "io error: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
        }
    }
}

impl std::error::Error for PushError {}

impl From<StorageError> for PushError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<SecretStoreError> for PushError {
    fn from(err: SecretStoreError) -> Self {
        Self::SecretStore(err)
    }
}

impl From<SecurityError> for PushError {
    fn from(err: SecurityError) -> Self {
        match err {
            SecurityError::SsrfBlocked(reason) => Self::SsrfBlocked(reason),
            other => Self::InvalidInput(other.to_string()),
        }
    }
}

impl From<io::Error> for PushError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// ECDSA P-256 VAPID 鍵ペア（秘密鍵は `Debug` で必ずマスクする）。
#[derive(Clone)]
pub struct VapidKeyPair {
    secret_key: SecretKey,
    public_key_bytes: [u8; 65],
    public_key_b64url: String,
}

impl fmt::Debug for VapidKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VapidKeyPair")
            .field("secret_key", &"[REDACTED]")
            .field("public_key_b64url", &self.public_key_b64url)
            .finish()
    }
}

impl VapidKeyPair {
    /// CSPRNG から新しい P-256 VAPID 鍵ペアを生成する。
    pub fn generate() -> Result<Self, PushError> {
        let secret_key = generate_p256_secret_key()?;
        Self::from_secret_key(secret_key)
    }

    /// 32 バイト生スカラーから VAPID 鍵ペアを復元する。
    pub fn from_private_key_bytes(bytes: &[u8]) -> Result<Self, PushError> {
        if bytes.len() != 32 {
            return Err(PushError::Crypto(format!(
                "VAPID private key must be 32 bytes, got {}",
                bytes.len()
            )));
        }
        let secret_key = SecretKey::from_slice(bytes)
            .map_err(|_| PushError::Crypto("invalid P-256 private key scalar".to_owned()))?;
        Self::from_secret_key(secret_key)
    }

    /// base64url（パディングなし）の 32 バイト秘密鍵から VAPID 鍵ペアを復元する。
    pub fn from_private_key_b64url(raw: &str) -> Result<Self, PushError> {
        let decoded = URL_SAFE_NO_PAD
            .decode(raw.trim())
            .map_err(|_| PushError::Crypto("invalid base64url VAPID private key".to_owned()))?;
        Self::from_private_key_bytes(&decoded)
    }

    fn from_secret_key(secret_key: SecretKey) -> Result<Self, PushError> {
        let encoded = secret_key.public_key().to_sec1_point(false);
        let bytes = encoded.as_bytes();
        if bytes.len() != 65 || bytes[0] != 0x04 {
            return Err(PushError::Crypto(
                "unexpected uncompressed SEC1 public key length".to_owned(),
            ));
        }
        let mut public_key_bytes = [0u8; 65];
        public_key_bytes.copy_from_slice(bytes);
        let public_key_b64url = URL_SAFE_NO_PAD.encode(public_key_bytes);
        Ok(Self {
            secret_key,
            public_key_bytes,
            public_key_b64url,
        })
    }

    /// 非圧縮 SEC1 公開鍵（65 バイト、`0x04 || x || y`）を返す。
    pub fn public_key_bytes(&self) -> &[u8; 65] {
        &self.public_key_bytes
    }

    /// base64url（パディングなし、87 文字）の公開鍵を返す。
    pub fn public_key_b64url(&self) -> &str {
        &self.public_key_b64url
    }

    /// 署名用 `SigningKey` を返す。
    pub fn signing_key(&self) -> SigningKey {
        SigningKey::from(&self.secret_key)
    }

    /// 秘密鍵を base64url の `SecretString` として出力する（永続化境界専用）。
    fn export_private_key_b64url(&self) -> SecretString {
        let raw = self.secret_key.to_bytes();
        SecretString::new(URL_SAFE_NO_PAD.encode(raw))
    }
}

/// CSPRNG を用いて有効な P-256 秘密鍵を生成する。
fn generate_p256_secret_key() -> Result<SecretKey, PushError> {
    let mut buf = [0u8; 32];
    for _ in 0..32 {
        getrandom::fill(&mut buf)
            .map_err(|err| PushError::Crypto(format!("CSPRNG failed: {err}")))?;
        if let Ok(sk) = SecretKey::from_slice(&buf) {
            return Ok(sk);
        }
    }
    Err(PushError::Crypto(
        "failed to sample valid P-256 scalar from CSPRNG".to_owned(),
    ))
}

/// RFC 8292 VAPID JWT クレーム。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VapidJwtClaims {
    pub aud: String,
    pub exp: u64,
    pub sub: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct VapidJwtHeader {
    typ: String,
    alg: String,
}

/// RFC 8292 §2.1 に従い VAPID `sub` クレームが有効な `mailto:` または `https://` URI であることを検証する。
pub fn validate_vapid_subject(subject: &str) -> Result<String, PushError> {
    let trimmed = subject.trim();
    if trimmed.is_empty() {
        return Err(PushError::InvalidInput(
            "VAPID subject must not be empty".to_owned(),
        ));
    }
    if let Some(addr) = trimmed.strip_prefix("mailto:") {
        if addr.is_empty() || !addr.contains('@') || addr.chars().any(char::is_whitespace) {
            return Err(PushError::InvalidInput(
                "VAPID mailto: subject must contain a valid address".to_owned(),
            ));
        }
        return Ok(trimmed.to_owned());
    }
    if trimmed.starts_with("https://") {
        let parsed = Url::parse(trimmed).map_err(|_| {
            PushError::InvalidInput("VAPID https:// subject must be a valid URL".to_owned())
        })?;
        if parsed.scheme() != "https" || parsed.host_str().is_none() {
            return Err(PushError::InvalidInput(
                "VAPID https:// subject must have a valid host".to_owned(),
            ));
        }
        return Ok(trimmed.to_owned());
    }
    Err(PushError::InvalidInput(
        "VAPID subject must start with 'mailto:' or 'https://'".to_owned(),
    ))
}

/// RFC 8292 `Authorization: vapid t=<ES256_P1363_JWT>, k=<pub_b64url>` ヘッダ値を生成する。
pub fn build_vapid_authorization_header(
    vapid: &VapidKeyPair,
    endpoint: &Url,
    subject: &str,
    now_secs: u64,
    ttl_secs: u64,
) -> Result<String, PushError> {
    let validated_subject = validate_vapid_subject(subject)?;
    let aud = endpoint.origin().ascii_serialization();
    if aud == "null" || aud.is_empty() {
        return Err(PushError::InvalidInput(
            "push endpoint must have a valid origin".to_owned(),
        ));
    }
    let clamped_ttl = ttl_secs.clamp(60, MAX_VAPID_JWT_TTL_SECS);
    let exp = now_secs.saturating_add(clamped_ttl);

    let header_json = serde_json::to_vec(&VapidJwtHeader {
        typ: "JWT".to_owned(),
        alg: "ES256".to_owned(),
    })
    .map_err(|err| PushError::Crypto(format!("failed to serialize JWT header: {err}")))?;

    let claims_json = serde_json::to_vec(&VapidJwtClaims {
        aud,
        exp,
        sub: validated_subject,
    })
    .map_err(|err| PushError::Crypto(format!("failed to serialize JWT claims: {err}")))?;

    let header_b64 = URL_SAFE_NO_PAD.encode(header_json);
    let claims_b64 = URL_SAFE_NO_PAD.encode(claims_json);
    let signing_input = format!("{header_b64}.{claims_b64}");

    let signing_key = vapid.signing_key();
    let signature: Signature = signing_key.sign(signing_input.as_bytes());
    // RFC 7515 / RFC 8292: ES256 JWT 署名は IEEE P1363 固定長 64 バイト (r || s) 形式。
    let raw_sig = signature.to_bytes();
    let sig_b64 = URL_SAFE_NO_PAD.encode(raw_sig);

    Ok(format!(
        "vapid t={signing_input}.{sig_b64}, k={}",
        vapid.public_key_b64url()
    ))
}

/// RFC 8292 `Authorization: vapid t=..., k=...` ヘッダの ES256 P1363 署名・`aud`・`exp`・公開鍵を検証する。
pub fn verify_vapid_authorization_header(
    auth_header: &str,
    expected_aud: &str,
    expected_public_key_b64url: &str,
    now_secs: u64,
) -> Result<VapidJwtClaims, PushError> {
    let rest = auth_header
        .strip_prefix("vapid ")
        .ok_or_else(|| PushError::Crypto("missing 'vapid ' prefix".to_owned()))?;

    let mut token_part: Option<&str> = None;
    let mut key_part: Option<&str> = None;
    for part in rest.split(',') {
        let trimmed = part.trim();
        if let Some(t) = trimmed.strip_prefix("t=") {
            token_part = Some(t);
        } else if let Some(k) = trimmed.strip_prefix("k=") {
            key_part = Some(k);
        }
    }

    let jwt =
        token_part.ok_or_else(|| PushError::Crypto("missing vapid t= parameter".to_owned()))?;
    let pub_b64 =
        key_part.ok_or_else(|| PushError::Crypto("missing vapid k= parameter".to_owned()))?;

    if pub_b64 != expected_public_key_b64url {
        return Err(PushError::Crypto(
            "vapid public key mismatch with expected server key".to_owned(),
        ));
    }

    let pub_bytes = URL_SAFE_NO_PAD
        .decode(pub_b64)
        .map_err(|_| PushError::Crypto("invalid base64url vapid public key".to_owned()))?;
    if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
        return Err(PushError::Crypto(
            "vapid public key must be 65-byte uncompressed SEC1".to_owned(),
        ));
    }
    let verifying_key = VerifyingKey::from_sec1_bytes(&pub_bytes)
        .map_err(|_| PushError::Crypto("invalid P-256 verifying key".to_owned()))?;

    let mut segments = jwt.split('.');
    let header_b64 = segments
        .next()
        .ok_or_else(|| PushError::Crypto("malformed JWT: missing header".to_owned()))?;
    let claims_b64 = segments
        .next()
        .ok_or_else(|| PushError::Crypto("malformed JWT: missing claims".to_owned()))?;
    let sig_b64 = segments
        .next()
        .ok_or_else(|| PushError::Crypto("malformed JWT: missing signature".to_owned()))?;
    if segments.next().is_some() {
        return Err(PushError::Crypto(
            "malformed JWT: unexpected extra segment".to_owned(),
        ));
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| PushError::Crypto("invalid JWT header base64url".to_owned()))?;
    let header: VapidJwtHeader = serde_json::from_slice(&header_bytes)
        .map_err(|_| PushError::Crypto("invalid JWT header JSON".to_owned()))?;
    if header.alg != "ES256" || header.typ != "JWT" {
        return Err(PushError::Crypto(format!(
            "unsupported JWT header: typ={}, alg={}",
            header.typ, header.alg
        )));
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| PushError::Crypto("invalid JWT signature base64url".to_owned()))?;
    if sig_bytes.len() != 64 {
        return Err(PushError::Crypto(format!(
            "ES256 P1363 signature must be 64 bytes, got {}",
            sig_bytes.len()
        )));
    }
    let signature = Signature::from_slice(&sig_bytes)
        .map_err(|_| PushError::Crypto("invalid ES256 P1363 signature bytes".to_owned()))?;

    let signing_input = format!("{header_b64}.{claims_b64}");
    verifying_key
        .verify(signing_input.as_bytes(), &signature)
        .map_err(|_| PushError::Crypto("VAPID ES256 signature verification failed".to_owned()))?;

    let claims_bytes = URL_SAFE_NO_PAD
        .decode(claims_b64)
        .map_err(|_| PushError::Crypto("invalid JWT claims base64url".to_owned()))?;
    let claims: VapidJwtClaims = serde_json::from_slice(&claims_bytes)
        .map_err(|_| PushError::Crypto("invalid JWT claims JSON".to_owned()))?;

    if claims.aud != expected_aud {
        return Err(PushError::Crypto(format!(
            "VAPID aud mismatch: expected '{expected_aud}', got '{}'",
            claims.aud
        )));
    }
    if claims.exp <= now_secs {
        return Err(PushError::Crypto("VAPID JWT expired".to_owned()));
    }
    if claims.exp > now_secs.saturating_add(24 * 60 * 60) {
        return Err(PushError::Crypto(
            "VAPID JWT exp exceeds 24 hours".to_owned(),
        ));
    }

    Ok(claims)
}

/// 購読者公開鍵 (`p256dh`, 65 バイト非圧縮 SEC1) と `auth_secret` (16 バイト) を検証・デコードする。
pub fn decode_and_validate_subscription_keys(
    p256dh_b64url: &str,
    auth_b64url: &str,
) -> Result<([u8; 65], [u8; 16]), PushError> {
    let p256dh_vec = URL_SAFE_NO_PAD
        .decode(p256dh_b64url.trim())
        .map_err(|_| PushError::InvalidInput("invalid base64url p256dh key".to_owned()))?;
    if p256dh_vec.len() != 65 || p256dh_vec[0] != 0x04 {
        return Err(PushError::InvalidInput(format!(
            "p256dh must be 65-byte uncompressed SEC1 point, got {} bytes",
            p256dh_vec.len()
        )));
    }
    // P-256 曲線上の有効点であることを検証
    let _ = PublicKey::from_sec1_bytes(&p256dh_vec).map_err(|_| {
        PushError::InvalidInput("p256dh is not a valid P-256 curve point".to_owned())
    })?;

    let auth_vec = URL_SAFE_NO_PAD
        .decode(auth_b64url.trim())
        .map_err(|_| PushError::InvalidInput("invalid base64url auth secret".to_owned()))?;
    if auth_vec.len() != 16 {
        return Err(PushError::InvalidInput(format!(
            "auth secret must be 16 bytes, got {} bytes",
            auth_vec.len()
        )));
    }

    let mut p256dh = [0u8; 65];
    p256dh.copy_from_slice(&p256dh_vec);
    let mut auth = [0u8; 16];
    auth.copy_from_slice(&auth_vec);
    Ok((p256dh, auth))
}

/// RFC 8291 (`aes128gcm`) に従い Web Push ペイロードを暗号化する（CSPRNG でエフェメラル鍵と salt を生成）。
pub fn encrypt_aes128gcm(
    plaintext: &[u8],
    ua_public_bytes: &[u8],
    auth_secret: &[u8],
) -> Result<Vec<u8>, PushError> {
    let ephemeral_secret = generate_p256_secret_key()?;
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt)
        .map_err(|err| PushError::Crypto(format!("CSPRNG salt failed: {err}")))?;
    let ephemeral_bytes = ephemeral_secret.to_bytes();
    encrypt_aes128gcm_with_ephemeral(
        plaintext,
        ua_public_bytes,
        auth_secret,
        ephemeral_bytes.as_slice(),
        &salt,
    )
}

/// RFC 8291 (`aes128gcm`) の決定論的暗号化（RFC 8291 Appendix A テストベクタ検証・テスト用）。
pub fn encrypt_aes128gcm_with_ephemeral(
    plaintext: &[u8],
    ua_public_bytes: &[u8],
    auth_secret: &[u8],
    as_secret_bytes: &[u8],
    salt: &[u8; 16],
) -> Result<Vec<u8>, PushError> {
    if plaintext.len() > MAX_AES128GCM_PLAINTEXT_BYTES {
        return Err(PushError::InvalidInput(format!(
            "push plaintext exceeds single-record limit ({} > {MAX_AES128GCM_PLAINTEXT_BYTES} bytes)",
            plaintext.len()
        )));
    }
    if ua_public_bytes.len() != 65 || ua_public_bytes[0] != 0x04 {
        return Err(PushError::InvalidInput(
            "ua_public must be 65-byte uncompressed SEC1 point".to_owned(),
        ));
    }
    if auth_secret.len() != 16 {
        return Err(PushError::InvalidInput(
            "auth_secret must be 16 bytes".to_owned(),
        ));
    }
    if as_secret_bytes.len() != 32 {
        return Err(PushError::InvalidInput(
            "as_secret must be 32 bytes".to_owned(),
        ));
    }

    let ua_public = PublicKey::from_sec1_bytes(ua_public_bytes)
        .map_err(|_| PushError::InvalidInput("ua_public is not a valid P-256 point".to_owned()))?;
    let as_secret = SecretKey::from_slice(as_secret_bytes)
        .map_err(|_| PushError::Crypto("invalid ephemeral P-256 private key".to_owned()))?;
    let as_public_encoded = as_secret.public_key().to_sec1_point(false);
    let as_public_bytes = as_public_encoded.as_bytes();
    if as_public_bytes.len() != 65 || as_public_bytes[0] != 0x04 {
        return Err(PushError::Crypto(
            "unexpected ephemeral public key encoding".to_owned(),
        ));
    }

    let shared = diffie_hellman(as_secret.to_nonzero_scalar(), ua_public.as_affine());
    let (cek, nonce_bytes) = derive_aes128gcm_key_and_nonce(
        shared.raw_secret_bytes().as_slice(),
        auth_secret,
        ua_public_bytes,
        as_public_bytes,
        salt,
    )?;

    let mut padded = Vec::with_capacity(plaintext.len() + 1);
    padded.extend_from_slice(plaintext);
    padded.push(0x02);

    let cipher = Aes128Gcm::new_from_slice(&cek)
        .map_err(|_| PushError::Crypto("failed to initialize AES-128-GCM cipher".to_owned()))?;
    let nonce = Nonce::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(&nonce, padded.as_slice())
        .map_err(|_| PushError::Crypto("AES-128-GCM encryption failed".to_owned()))?;

    // RFC 8188 / RFC 8291 86B ヘッダ: salt(16) || rs(4, BE=4096) || idlen(1, =65) || as_public(65)
    let mut out = Vec::with_capacity(16 + 4 + 1 + 65 + ciphertext.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&AES128GCM_RECORD_SIZE.to_be_bytes());
    out.push(65u8);
    out.extend_from_slice(as_public_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// RFC 8291 (`aes128gcm`) 暗号文を購読者秘密鍵と `auth_secret` で復号する（往復検証・テスト用）。
pub fn decrypt_aes128gcm(
    encrypted: &[u8],
    ua_private_bytes: &[u8],
    auth_secret: &[u8],
) -> Result<Vec<u8>, PushError> {
    if encrypted.len() < 86 + 1 + 16 {
        return Err(PushError::Crypto(
            "encrypted aes128gcm payload is too short".to_owned(),
        ));
    }
    if ua_private_bytes.len() != 32 {
        return Err(PushError::InvalidInput(
            "ua_private must be 32 bytes".to_owned(),
        ));
    }
    if auth_secret.len() != 16 {
        return Err(PushError::InvalidInput(
            "auth_secret must be 16 bytes".to_owned(),
        ));
    }

    let mut salt = [0u8; 16];
    salt.copy_from_slice(&encrypted[0..16]);
    let rs = u32::from_be_bytes([encrypted[16], encrypted[17], encrypted[18], encrypted[19]]);
    if rs < 18 {
        return Err(PushError::Crypto(format!("invalid record size: {rs}")));
    }
    let id_len = usize::from(encrypted[20]);
    if id_len != 65 {
        return Err(PushError::Crypto(format!(
            "expected 65-byte keyid in aes128gcm header, got {id_len}"
        )));
    }
    let as_public_bytes = &encrypted[21..86];
    let ciphertext = &encrypted[86..];

    let ua_secret = SecretKey::from_slice(ua_private_bytes)
        .map_err(|_| PushError::Crypto("invalid ua_private scalar".to_owned()))?;
    let ua_public_encoded = ua_secret.public_key().to_sec1_point(false);
    let ua_public_bytes = ua_public_encoded.as_bytes();
    let as_public = PublicKey::from_sec1_bytes(as_public_bytes)
        .map_err(|_| PushError::Crypto("invalid as_public point in header".to_owned()))?;

    let shared = diffie_hellman(ua_secret.to_nonzero_scalar(), as_public.as_affine());
    let (cek, nonce_bytes) = derive_aes128gcm_key_and_nonce(
        shared.raw_secret_bytes().as_slice(),
        auth_secret,
        ua_public_bytes,
        as_public_bytes,
        &salt,
    )?;

    let cipher = Aes128Gcm::new_from_slice(&cek)
        .map_err(|_| PushError::Crypto("failed to initialize AES-128-GCM cipher".to_owned()))?;
    let nonce = Nonce::from(nonce_bytes);
    let mut padded = cipher.decrypt(&nonce, ciphertext).map_err(|_| {
        PushError::Crypto("AES-128-GCM decryption/authentication failed".to_owned())
    })?;

    // 末尾の 0x00 パディングを除去し、最終デリミタ 0x02 を検証
    while padded.last() == Some(&0x00) {
        padded.pop();
    }
    match padded.pop() {
        Some(0x02) => Ok(padded),
        other => Err(PushError::Crypto(format!(
            "invalid aes128gcm final record delimiter: {other:?}"
        ))),
    }
}

fn derive_aes128gcm_key_and_nonce(
    ecdh_secret: &[u8],
    auth_secret: &[u8],
    ua_public_bytes: &[u8],
    as_public_bytes: &[u8],
    salt: &[u8; 16],
) -> Result<([u8; 16], [u8; 12]), PushError> {
    // 1. PRK_key = HKDF-Extract(salt=auth_secret, IKM=ecdh_secret)
    let prk_key = Hkdf::<Sha256>::new(Some(auth_secret), ecdh_secret);

    // 2. IKM = HKDF-Expand(PRK_key, b"WebPush: info\0" || ua_public || as_public, 32)
    let mut key_info = Vec::with_capacity(14 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info\0");
    key_info.extend_from_slice(ua_public_bytes);
    key_info.extend_from_slice(as_public_bytes);
    let mut ikm = [0u8; 32];
    prk_key
        .expand(&key_info, &mut ikm)
        .map_err(|_| PushError::Crypto("HKDF-Expand for WebPush IKM failed".to_owned()))?;

    // 3. PRK = HKDF-Extract(salt=salt, IKM=IKM)
    let prk = Hkdf::<Sha256>::new(Some(salt), &ikm);

    // 4. CEK (16B) & NONCE (12B)
    let mut cek = [0u8; 16];
    prk.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .map_err(|_| PushError::Crypto("HKDF-Expand for CEK failed".to_owned()))?;

    let mut nonce = [0u8; 12];
    prk.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .map_err(|_| PushError::Crypto("HKDF-Expand for NONCE failed".to_owned()))?;

    Ok((cek, nonce))
}

/// サイレント Push 回避と機密除外を満たす可視通知ペイロード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushNotificationPayload {
    pub title: String,
    pub body: String,
    pub tag: String,
    pub url: String,
    pub kind: String,
    pub attention_id: String,
    pub workspace_id: String,
    pub session_id: String,
}

fn attention_kind_str(kind: AttentionKind) -> &'static str {
    match kind {
        AttentionKind::ToolApproval => "tool_approval",
        AttentionKind::ClarificationQuestion => "clarification_question",
        AttentionKind::LeaseConflict => "lease_conflict",
        AttentionKind::SecretInput => "secret_input",
        AttentionKind::StageOrBudgetGate => "stage_or_budget_gate",
        AttentionKind::AgentTask => "agent_task",
    }
}

fn build_attention_triage_url(attention_id: &str) -> String {
    let mut url =
        Url::parse("https://placeholder.invalid/").expect("static placeholder URL must parse");
    url.query_pairs_mut()
        .append_pair("view", "triage")
        .append_pair("attention", attention_id);
    format!("/?{}", url.query().unwrap_or_default())
}

/// `AttentionItem` を機密除外済みの可視通知ペイロードへ変換する。
///
/// - `SecretInput`: `title` / `description` / `payload_json` / `options` を一切使用せず固定の安全な案内文のみを送出する。
/// - `ToolApproval`: `payload_json` や生コマンド引数・SQL リテラル・`title`・`description` を一切含めず、
///   安全なツール種別名（厳格な識別子のみ）とセッション識別子に限定する。
/// - その他: `payload_json` 非同梱、秘密パターン `[REDACTED]` マスク、最大 80 文字切り詰めを強制する。
pub fn build_safe_push_payload(item: &AttentionItem) -> PushNotificationPayload {
    let brand = BrandConfig::load();
    let kind_str = attention_kind_str(item.kind).to_owned();
    let url = build_attention_triage_url(&item.attention_id);
    let tag = format!("{}-attention-{}", brand.cli_name, item.attention_id);

    let (title, body) = match item.kind {
        AttentionKind::SecretInput => (
            "秘密情報の入力が必要です".to_owned(),
            "アプリを開いて認証または秘密情報の入力を完了してください。".to_owned(),
        ),
        AttentionKind::ToolApproval => {
            let safe_tool = extract_safe_tool_name(item.payload_json.as_deref());
            let session_short = truncate_chars(&item.session_id, 24);
            let body = match safe_tool {
                Some(tool) => format!("ツール ({tool}) の実行承認が必要です（{session_short}）。"),
                None => format!("ツール実行の承認が必要です（{session_short}）。"),
            };
            ("ツール実行の承認が必要です".to_owned(), body)
        }
        AttentionKind::ClarificationQuestion => {
            let raw = non_empty_preferred(&item.title, item.description.as_deref())
                .unwrap_or("エージェントからの確認事項があります。");
            (
                "確認事項があります".to_owned(),
                sanitize_and_truncate_body(raw, MAX_SAFE_BODY_CHARS),
            )
        }
        AttentionKind::LeaseConflict => {
            let raw = non_empty_preferred(&item.title, item.description.as_deref())
                .unwrap_or("実行ターゲットのリース競合が発生しました。");
            (
                "リース競合が発生しました".to_owned(),
                sanitize_and_truncate_body(raw, MAX_SAFE_BODY_CHARS),
            )
        }
        AttentionKind::StageOrBudgetGate => {
            let raw = non_empty_preferred(&item.title, item.description.as_deref())
                .unwrap_or("ワークフローの承認ゲートで待機しています。");
            (
                "承認ゲートで待機中です".to_owned(),
                sanitize_and_truncate_body(raw, MAX_SAFE_BODY_CHARS),
            )
        }
        AttentionKind::AgentTask => {
            let raw = non_empty_preferred(&item.title, item.description.as_deref())
                .unwrap_or("エージェントからの確認タスクが追加されました。");
            (
                "エージェントからの確認タスク".to_owned(),
                sanitize_and_truncate_body(raw, MAX_SAFE_BODY_CHARS),
            )
        }
    };

    PushNotificationPayload {
        title,
        body,
        tag,
        url,
        kind: kind_str,
        attention_id: item.attention_id.clone(),
        workspace_id: item.workspace_id.clone(),
        session_id: item.session_id.clone(),
    }
}

/// テスト通知用の可視ペイロードを生成する。
pub fn build_test_push_payload() -> PushNotificationPayload {
    let brand = BrandConfig::load();
    PushNotificationPayload {
        title: format!("{} 通知テスト", brand.app_name),
        body: "Web Push および通知設定は正常に動作しています。".to_owned(),
        tag: format!("{}-push-test", brand.cli_name),
        url: "/?view=triage".to_owned(),
        kind: "test".to_owned(),
        attention_id: "test".to_owned(),
        workspace_id: String::new(),
        session_id: String::new(),
    }
}

fn non_empty_preferred<'a>(primary: &'a str, fallback: Option<&'a str>) -> Option<&'a str> {
    let p = primary.trim();
    if !p.is_empty() {
        return Some(p);
    }
    fallback.map(str::trim).filter(|s| !s.is_empty())
}

/// `ToolApproval` の `payload_json` から厳格に安全なツール種別名のみを抽出する。
fn extract_safe_tool_name(payload_json: Option<&str>) -> Option<String> {
    let raw = payload_json?;
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let candidate = obj
        .get("tool_name")
        .or_else(|| obj.get("tool"))
        .and_then(serde_json::Value::as_str)?
        .trim();
    if candidate.is_empty() || candidate.len() > 32 {
        return None;
    }
    let bytes = candidate.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return None;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    if candidate.starts_with("sk-")
        || candidate.starts_with("ghp_")
        || candidate.contains("secret")
        || candidate.contains("token")
        || candidate.contains("password")
    {
        return None;
    }
    Some(candidate.to_owned())
}

/// 通知本文から秘密パターンを `[REDACTED]` へ置換し、空白を正規化して最大 `max_chars` 文字に切り詰める。
pub fn sanitize_and_truncate_body(raw: &str, max_chars: usize) -> String {
    let redacted = redact_sensitive_text(raw);
    let normalized = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&normalized, max_chars)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut trimmed: String = head.chars().take(max_chars.saturating_sub(1)).collect();
        trimmed.push('\u{2026}');
        trimmed
    } else {
        head
    }
}

/// 秘密トークン・API キー・認証代入パターンを `[REDACTED]` でマスクする。
pub fn redact_sensitive_text(input: &str) -> String {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        // "Bearer <token>" / "Basic <token>" パターン
        if tok.eq_ignore_ascii_case("bearer") && i + 1 < tokens.len() {
            out.push("Bearer [REDACTED]".to_owned());
            i += 2;
            continue;
        }
        if tok.eq_ignore_ascii_case("basic") && i + 1 < tokens.len() {
            out.push("Basic [REDACTED]".to_owned());
            i += 2;
            continue;
        }
        // "KEY=" / "TOKEN:" / "Authorization:" の後ろが空白区切りの値になっている場合
        if is_sensitive_key_only_prefix(tok) && i + 1 < tokens.len() {
            if (tokens[i + 1].eq_ignore_ascii_case("bearer")
                || tokens[i + 1].eq_ignore_ascii_case("basic"))
                && i + 2 < tokens.len()
            {
                out.push("[REDACTED]".to_owned());
                i += 3;
            } else {
                out.push("[REDACTED]".to_owned());
                i += 2;
            }
            continue;
        }
        out.push(redact_single_token(tok));
        i += 1;
    }
    out.join(" ")
}

fn is_sensitive_key_name(name: &str) -> bool {
    let normalized = name.to_ascii_uppercase().replace('-', "_");
    let trimmed = normalized.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
    if trimmed.is_empty() {
        return false;
    }
    trimmed.contains("TOKEN")
        || trimmed.contains("SECRET")
        || trimmed.contains("PASSWORD")
        || trimmed.contains("PASSWD")
        || trimmed.contains("APIKEY")
        || trimmed.contains("API_KEY")
        || trimmed.ends_with("_KEY")
        || trimmed == "KEY"
        || trimmed.contains("CREDENTIAL")
        || trimmed.contains("AUTHORIZATION")
        || trimmed == "AUTH"
        || trimmed.ends_with("_AUTH")
        || trimmed.contains("JWT")
        || trimmed.contains("PRIVATE")
}

fn is_sensitive_key_only_prefix(tok: &str) -> bool {
    if let Some(stem) = tok.strip_suffix('=').or_else(|| tok.strip_suffix(':')) {
        return is_sensitive_key_name(stem);
    }
    false
}

const KNOWN_SECRET_PREFIXES: &[&str] = &[
    "github_pat_",
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "AKIA",
    "AIza",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "eyJ",
];

fn is_secret_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn has_secret_token_prefix(s: &str) -> bool {
    let trimmed =
        s.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';'));
    KNOWN_SECRET_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix) && trimmed.len() > prefix.len())
}

/// トークン内の任意位置に出現する既知秘密プレフィックスを `[REDACTED]` へ置換する。
fn redact_embedded_secret_prefixes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let rest = &input[i..];
        let matched_prefix = KNOWN_SECRET_PREFIXES
            .iter()
            .copied()
            .find(|prefix| rest.starts_with(prefix));

        if let Some(prefix) = matched_prefix {
            let prev_is_ascii_alnum = input[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
            let after_prefix = i + prefix.len();
            let has_tail = after_prefix < bytes.len() && is_secret_token_char(bytes[after_prefix]);

            if !prev_is_ascii_alnum && has_tail {
                out.push_str(&input[cursor..i]);
                out.push_str("[REDACTED]");
                let mut end = after_prefix;
                while end < bytes.len() && is_secret_token_char(bytes[end]) {
                    end += 1;
                }
                cursor = end;
                i = end;
                continue;
            }
        }

        // UTF-8 文字境界に沿って 1 文字進める
        let step = rest.chars().next().map_or(1, char::len_utf8);
        i += step;
    }

    if cursor == 0 {
        return input.to_owned();
    }
    out.push_str(&input[cursor..]);
    out
}

/// URL authority 内の userinfo (`scheme://user:pass@host/...`) を `[REDACTED]@` にマスクする。
fn redact_url_userinfo(tok: &str) -> String {
    let Some(scheme_end) = tok.find("://") else {
        return tok.to_owned();
    };
    let after_scheme = scheme_end + 3;
    let rest = &tok[after_scheme..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if let Some(at_pos) = authority.rfind('@') {
        let mut out = String::with_capacity(tok.len());
        out.push_str(&tok[..after_scheme]);
        out.push_str("[REDACTED]@");
        out.push_str(&authority[at_pos + 1..]);
        out.push_str(&rest[authority_end..]);
        return out;
    }
    tok.to_owned()
}

fn redact_query_segment(seg: &str) -> String {
    if let Some((k, v)) = seg.split_once('=')
        && !v.is_empty()
        && (is_sensitive_key_name(k) || has_secret_token_prefix(v))
    {
        return format!("{k}=[REDACTED]");
    }
    redact_embedded_secret_prefixes(seg)
}

fn redact_single_token(tok: &str) -> String {
    let with_safe_userinfo = redact_url_userinfo(tok);
    let current = with_safe_userinfo.as_str();

    if has_secret_token_prefix(current) {
        return "[REDACTED]".to_owned();
    }

    // クエリ・パラメータ連結 (`?` / `&` / `;`) は各セグメントを個別に検査・マスク
    if current.contains(['?', '&', ';']) {
        let mut out = String::with_capacity(current.len());
        let mut seg_start = 0usize;
        for (idx, ch) in current.char_indices() {
            if matches!(ch, '?' | '&' | ';') {
                out.push_str(&redact_query_segment(&current[seg_start..idx]));
                out.push(ch);
                seg_start = idx + ch.len_utf8();
            }
        }
        out.push_str(&redact_query_segment(&current[seg_start..]));
        return out;
    }

    for sep in ['=', ':'] {
        if let Some((k, v)) = current.split_once(sep)
            && !v.is_empty()
            && (is_sensitive_key_name(k) || has_secret_token_prefix(v))
        {
            return "[REDACTED]".to_owned();
        }
    }

    redact_embedded_secret_prefixes(current)
}

/// DNS 解決結果がプライベート/予約済み IP に該当した場合の SSRF 遮断エラー。
#[derive(Debug, Clone)]
struct SsrfBlockedDnsError(String);

impl fmt::Display for SsrfBlockedDnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ssrf_blocked: {}", self.0)
    }
}

impl std::error::Error for SsrfBlockedDnsError {}

/// DNS リバインディングを遮断する `reqwest::dns::Resolve` 実装。
#[derive(Debug, Clone, Copy)]
struct SsrfGuardingResolver {
    allow_loopback_for_tests: bool,
}

impl SsrfGuardingResolver {
    fn validate_addrs(&self, addrs: &[SocketAddr]) -> Result<(), SsrfBlockedDnsError> {
        for addr in addrs {
            let ip = addr.ip();
            if self.allow_loopback_for_tests && ip.is_loopback() {
                continue;
            }
            if let Err(err) = validate_resolved_ip_not_private(ip) {
                return Err(SsrfBlockedDnsError(err.to_string()));
            }
        }
        Ok(())
    }
}

impl Resolve for SsrfGuardingResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let resolver = *self;
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?
                .collect();

            if addrs.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(io::Error::new(
                    io::ErrorKind::NotFound,
                    "DNS resolution returned no addresses",
                ));
                return Err(err);
            }

            if let Err(err) = resolver.validate_addrs(&addrs) {
                let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(err);
                return Err(boxed);
            }

            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn build_http_client(
    timeout: Duration,
    allow_loopback_for_tests: bool,
) -> Result<reqwest::Client, PushError> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(SsrfGuardingResolver {
            allow_loopback_for_tests,
        }))
        .build()
        .map_err(|err| PushError::HttpClient(err.to_string()))
}

/// `SecretStore` 内に保存する Webhook 秘密情報（`Debug` マスク）。
#[derive(Clone, Serialize, Deserialize)]
pub struct WebhookSecretPayload {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token: Option<String>,
}

impl fmt::Debug for WebhookSecretPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookSecretPayload")
            .field("url", &"[REDACTED]")
            .field("has_bearer_token", &self.bearer_token.is_some())
            .finish()
    }
}

/// `webhook_id` から `SecretStore` の `validate_provider_id` 準拠かつ非衝突の `secret_ref` を生成する。
pub fn webhook_secret_ref(webhook_id: &str) -> String {
    let digest = Sha256::digest(webhook_id.as_bytes());
    let suffix = hex::encode(&digest[..8]);
    let prefix_literal = "push_wh_";
    let max_prefix_len = 64 - prefix_literal.len() - 1 - suffix.len();

    let mut sanitized = String::with_capacity(64);
    sanitized.push_str(prefix_literal);
    for ch in webhook_id.chars().take(max_prefix_len) {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '_' || lower == '-' {
            sanitized.push(lower);
        } else {
            sanitized.push('_');
        }
    }
    sanitized.push('_');
    sanitized.push_str(&suffix);
    sanitized
}

/// 単一 Web Push 配信結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebPushDeliveryOutcome {
    Delivered,
    RemovedGone {
        subscription_id: String,
        status_code: u16,
    },
    Failed {
        subscription_id: String,
        reason: String,
    },
}

/// 単一補助 Webhook 配信結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookDeliveryOutcome {
    Delivered {
        status_code: u16,
    },
    Failed {
        webhook_id: String,
        status_code: Option<u16>,
        reason: String,
    },
}

/// 1 回の通知ディスパッチ全体の集計レポート。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushDispatchReport {
    pub delivered: u32,
    pub removed_gone_ids: Vec<String>,
    pub failures: Vec<String>,
}

impl PushDispatchReport {
    /// `push.test` RPC 応答型へ変換する。
    pub fn into_push_test_result(self) -> PushTestResult {
        PushTestResult {
            delivered: self.delivered,
            removed_gone: u32::try_from(self.removed_gone_ids.len()).unwrap_or(u32::MAX),
            failures: self.failures,
        }
    }
}

/// VAPID Web Push & 補助 Webhook 配信サービス本体。
#[derive(Clone)]
pub struct PushService {
    storage: SqliteStorage,
    secret_store: Arc<dyn SecretStore>,
    data_dir: PathBuf,
    vapid: Arc<OnceCell<VapidKeyPair>>,
    secret_store_key: String,
    subject: String,
    http: reqwest::Client,
    allow_loopback_for_tests: bool,
    request_timeout: Duration,
}

impl fmt::Debug for PushService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushService")
            .field("data_dir", &self.data_dir)
            .field("vapid", &self.vapid.get())
            .field("subject", &self.subject)
            .field("allow_loopback_for_tests", &self.allow_loopback_for_tests)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl PushService {
    /// VAPID 鍵の読み込み・生成を初回利用時まで遅延してサービスを構築する。
    ///
    /// 起動時は `subject` 検証と HTTP クライアント構築のみを行い、OS Keychain や
    /// `push_vapid_meta` へのアクセスを行わない。
    pub fn new_lazy(
        storage: SqliteStorage,
        secret_store: Arc<dyn SecretStore>,
        data_dir: PathBuf,
        subject: impl Into<String>,
        secret_store_key: impl Into<String>,
    ) -> Result<Self, PushError> {
        let subject_str = {
            let s = subject.into();
            if s.trim().is_empty() {
                validate_vapid_subject(&default_vapid_subject())?
            } else {
                validate_vapid_subject(&s)?
            }
        };
        let http = build_http_client(DEFAULT_PUSH_HTTP_TIMEOUT, false)?;
        Ok(Self {
            storage,
            secret_store,
            data_dir,
            vapid: Arc::new(OnceCell::new()),
            secret_store_key: secret_store_key.into(),
            subject: subject_str,
            http,
            allow_loopback_for_tests: false,
            request_timeout: DEFAULT_PUSH_HTTP_TIMEOUT,
        })
    }

    /// DB の `push_vapid_meta` と `SecretStore`（既定キー `VAPID_SECRET_STORE_KEY` または `<data_dir>/vapid_private.key`）を照合し、
    /// VAPID 鍵ペアを復元または初回生成・永続化してサービスを初期化する。
    pub async fn initialize(
        storage: SqliteStorage,
        secret_store: Arc<dyn SecretStore>,
        data_dir: PathBuf,
        subject: impl Into<String>,
    ) -> Result<Self, PushError> {
        Self::initialize_with_secret_key(
            storage,
            secret_store,
            data_dir,
            subject,
            VAPID_SECRET_STORE_KEY,
        )
        .await
    }

    /// DB の `push_vapid_meta` と指定 `secret_store_key`（または `<data_dir>/vapid_private.key`）を照合し、
    /// VAPID 鍵ペアを復元または初回生成・永続化してサービスを初期化する。
    pub async fn initialize_with_secret_key(
        storage: SqliteStorage,
        secret_store: Arc<dyn SecretStore>,
        data_dir: PathBuf,
        subject: impl Into<String>,
        secret_store_key: &str,
    ) -> Result<Self, PushError> {
        let service = Self::new_lazy(storage, secret_store, data_dir, subject, secret_store_key)?;
        let _ = service.ensure_vapid().await?;
        Ok(service)
    }

    /// VAPID 鍵ペアをオンデマンドで読み込みまたは初回生成・永続化して返す。
    pub async fn ensure_vapid(&self) -> Result<&VapidKeyPair, PushError> {
        self.vapid
            .get_or_try_init(|| async {
                let existing_meta = self.storage.get_vapid_meta().await?;
                let fallback_key_path = self.data_dir.join(VAPID_FALLBACK_KEY_FILE);

                let secret_store_for_load = Arc::clone(&self.secret_store);
                let fallback_for_load = fallback_key_path.clone();
                let key_for_load = self.secret_store_key.clone();
                let meta_for_load = existing_meta.clone();
                let restored = tokio::task::spawn_blocking(move || {
                    load_existing_vapid_key(
                        meta_for_load.as_ref(),
                        secret_store_for_load.as_ref(),
                        &fallback_for_load,
                        &key_for_load,
                    )
                })
                .await
                .map_err(|err| PushError::Io(format!("VAPID load task join failed: {err}")))??;

                match (existing_meta, restored) {
                    (
                        Some(meta),
                        Some(LoadedVapidKey::Matched {
                            keypair,
                            storage_kind,
                            needs_meta_sync,
                        }),
                    ) => {
                        if needs_meta_sync {
                            self.storage
                                .upsert_vapid_meta(&PushVapidMetaRecord {
                                    public_key_b64url: meta.public_key_b64url,
                                    subject: meta.subject,
                                    secret_storage_kind: storage_kind,
                                    created_at_ms: meta.created_at_ms,
                                    rotated_at_ms: meta.rotated_at_ms,
                                })
                                .await?;
                        }
                        Ok(keypair)
                    }
                    (
                        None,
                        Some(LoadedVapidKey::FoundWithoutMeta {
                            keypair,
                            storage_kind,
                        }),
                    ) => {
                        let now = unix_time_ms();
                        self.storage
                            .upsert_vapid_meta(&PushVapidMetaRecord {
                                public_key_b64url: keypair.public_key_b64url().to_owned(),
                                subject: self.subject.clone(),
                                secret_storage_kind: storage_kind,
                                created_at_ms: now,
                                rotated_at_ms: now,
                            })
                            .await?;
                        Ok(keypair)
                    }
                    (Some(meta), None) => {
                        warn!(
                            expected_public_key = %meta.public_key_b64url,
                            storage_kind = %meta.secret_storage_kind,
                            "VAPID private key is missing or does not match stored metadata; regenerating keypair"
                        );
                        let keypair = VapidKeyPair::generate()?;
                        let kp_for_persist = keypair.clone();
                        let secret_store_for_persist = Arc::clone(&self.secret_store);
                        let fallback_for_persist = fallback_key_path.clone();
                        let key_for_persist = self.secret_store_key.clone();
                        let storage_kind = tokio::task::spawn_blocking(move || {
                            persist_vapid_private_key(
                                &kp_for_persist,
                                secret_store_for_persist.as_ref(),
                                &fallback_for_persist,
                                &key_for_persist,
                            )
                        })
                        .await
                        .map_err(|err| {
                            PushError::Io(format!("VAPID persist task join failed: {err}"))
                        })??;
                        let now = unix_time_ms();
                        self.storage
                            .upsert_vapid_meta(&PushVapidMetaRecord {
                                public_key_b64url: keypair.public_key_b64url().to_owned(),
                                subject: self.subject.clone(),
                                secret_storage_kind: storage_kind,
                                created_at_ms: meta.created_at_ms,
                                rotated_at_ms: now,
                            })
                            .await?;
                        Ok(keypair)
                    }
                    (None, None) => {
                        let keypair = VapidKeyPair::generate()?;
                        let kp_for_persist = keypair.clone();
                        let secret_store_for_persist = Arc::clone(&self.secret_store);
                        let fallback_for_persist = fallback_key_path.clone();
                        let key_for_persist = self.secret_store_key.clone();
                        let storage_kind = tokio::task::spawn_blocking(move || {
                            persist_vapid_private_key(
                                &kp_for_persist,
                                secret_store_for_persist.as_ref(),
                                &fallback_for_persist,
                                &key_for_persist,
                            )
                        })
                        .await
                        .map_err(|err| {
                            PushError::Io(format!("VAPID persist task join failed: {err}"))
                        })??;
                        let now = unix_time_ms();
                        self.storage
                            .upsert_vapid_meta(&PushVapidMetaRecord {
                                public_key_b64url: keypair.public_key_b64url().to_owned(),
                                subject: self.subject.clone(),
                                secret_storage_kind: storage_kind,
                                created_at_ms: now,
                                rotated_at_ms: now,
                            })
                            .await?;
                        Ok(keypair)
                    }
                    _ => Err(PushError::Crypto(
                        "unexpected VAPID key initialization state".to_owned(),
                    )),
                }
            })
            .await
    }

    /// オンデマンド初期化を行った上で base64url VAPID 公開鍵を返す。
    pub async fn ensure_public_key_b64url(&self) -> Result<&str, PushError> {
        Ok(self.ensure_vapid().await?.public_key_b64url())
    }

    /// テスト用にローカルループバック HTTP モックサーバー宛て送信を許可/禁止する。
    pub fn with_allow_loopback_for_tests(mut self, allow: bool) -> Result<Self, PushError> {
        self.allow_loopback_for_tests = allow;
        self.http = build_http_client(self.request_timeout, allow)?;
        Ok(self)
    }

    /// HTTP リクエストタイムアウトを変更する（テストでの決定論的タイムアウト検証用）。
    pub fn with_request_timeout(mut self, timeout: Duration) -> Result<Self, PushError> {
        self.request_timeout = timeout;
        self.http = build_http_client(timeout, self.allow_loopback_for_tests)?;
        Ok(self)
    }

    /// ブラウザ `pushManager.subscribe` 用の 87 文字 base64url VAPID 公開鍵を同期的に返す。
    ///
    /// # 前提条件
    /// [`PushService::initialize`] / [`PushService::initialize_with_secret_key`] で構築済み、
    /// または [`PushService::ensure_vapid`] 完了後にのみ呼び出すこと。
    /// [`PushService::new_lazy`] 経路では [`PushService::ensure_public_key_b64url`] を使用すること。
    ///
    /// # Panics
    /// VAPID 鍵ペアが未初期化の状態で呼び出した場合にパニックする。
    pub fn public_key_b64url(&self) -> &str {
        self.vapid_key_pair().public_key_b64url()
    }

    /// 内部 VAPID 鍵ペア参照を同期的に返す。
    ///
    /// # 前提条件
    /// [`PushService::initialize`] / [`PushService::initialize_with_secret_key`] で構築済み、
    /// または [`PushService::ensure_vapid`] 完了後にのみ呼び出すこと。
    /// [`PushService::new_lazy`] 経路では [`PushService::ensure_vapid`] を使用すること。
    ///
    /// # Panics
    /// VAPID 鍵ペアが未初期化の状態で呼び出した場合にパニックする。
    pub fn vapid_key_pair(&self) -> &VapidKeyPair {
        self.vapid
            .get()
            .expect("VAPID keypair must be initialized before calling vapid_key_pair()")
    }

    /// `push.subscribe` 入力のエンドポイント SSRF 検証および `p256dh` / `auth` 鍵検証を行う。
    pub fn validate_subscription_params(
        &self,
        params: &PushSubscribeParams,
    ) -> Result<(), PushError> {
        let _ = validate_outbound_https_url(&params.endpoint, self.allow_loopback_for_tests)?;
        let _ = decode_and_validate_subscription_keys(&params.p256dh_b64url, &params.auth_b64url)?;
        Ok(())
    }

    /// Webhook 秘密 URL と任意の Bearer トークンを `SecretStore` へ保存する。
    pub fn store_webhook_secret(
        &self,
        secret_ref: &str,
        url: &str,
        bearer_token: Option<&str>,
    ) -> Result<(), PushError> {
        let _ = validate_outbound_https_url(url, self.allow_loopback_for_tests)?;
        let validated_bearer = match bearer_token {
            Some(raw) => {
                if raw.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
                    return Err(PushError::InvalidInput(
                        "bearer_token must contain only printable ASCII characters without control characters"
                            .to_owned(),
                    ));
                }
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    HeaderValue::from_str(&format!("Bearer {trimmed}")).map_err(|_| {
                        PushError::InvalidInput(
                            "bearer_token cannot be formatted as a valid Authorization header"
                                .to_owned(),
                        )
                    })?;
                    Some(trimmed.to_owned())
                }
            }
            None => None,
        };
        let payload = WebhookSecretPayload {
            url: url.trim().to_owned(),
            bearer_token: validated_bearer,
        };
        let encoded = serde_json::to_string(&payload).map_err(|err| {
            PushError::SecretStore(SecretStoreError::Internal(format!(
                "serialize webhook secret: {err}"
            )))
        })?;
        self.secret_store
            .set_provider_key(secret_ref, SecretString::new(encoded))?;
        Ok(())
    }

    /// `SecretStore` から Webhook 秘密情報を削除する。
    pub fn delete_webhook_secret(&self, secret_ref: &str) -> Result<bool, PushError> {
        Ok(self.secret_store.delete_provider_key(secret_ref)?)
    }

    /// `SecretStore` から Webhook 秘密情報を読み出す。
    pub fn load_webhook_secret(&self, secret_ref: &str) -> Result<WebhookSecretPayload, PushError> {
        let secret = self
            .secret_store
            .get_provider_key(secret_ref)?
            .ok_or_else(|| PushError::NotFound("webhook secret not found".to_owned()))?;
        let raw = secret.expose_secret().trim();
        if let Ok(parsed) = serde_json::from_str::<WebhookSecretPayload>(raw) {
            return Ok(parsed);
        }
        Ok(WebhookSecretPayload {
            url: raw.to_owned(),
            bearer_token: None,
        })
    }

    /// 単一 Web Push 購読へ暗号化ペイロードを送信し、結果に応じて DB 更新または `410`/`404` 自動削除を行う。
    pub async fn send_web_push(
        &self,
        subscription: &StoredPushSubscription,
        payload: &PushNotificationPayload,
    ) -> WebPushDeliveryOutcome {
        let now_ms = unix_time_ms();
        let parsed_url = match validate_outbound_https_url(
            &subscription.endpoint,
            self.allow_loopback_for_tests,
        ) {
            Ok(url) => url,
            Err(err) => {
                let reason = format!("ssrf_blocked: {err}");
                let _ = self
                    .storage
                    .record_push_subscription_delivery(
                        &subscription.subscription_id,
                        false,
                        now_ms,
                        Some(&reason),
                    )
                    .await;
                return WebPushDeliveryOutcome::Failed {
                    subscription_id: subscription.subscription_id.clone(),
                    reason,
                };
            }
        };

        let (ua_public, auth_secret) = match decode_and_validate_subscription_keys(
            &subscription.p256dh_b64url,
            &subscription.auth_b64url,
        ) {
            Ok(keys) => keys,
            Err(err) => {
                let reason = format!("invalid_subscription_keys: {err}");
                let _ = self
                    .storage
                    .record_push_subscription_delivery(
                        &subscription.subscription_id,
                        false,
                        now_ms,
                        Some(&reason),
                    )
                    .await;
                return WebPushDeliveryOutcome::Failed {
                    subscription_id: subscription.subscription_id.clone(),
                    reason,
                };
            }
        };

        let plaintext = match serde_json::to_vec(payload) {
            Ok(bytes) => bytes,
            Err(err) => {
                let reason = format!("payload_serialize_error: {err}");
                return WebPushDeliveryOutcome::Failed {
                    subscription_id: subscription.subscription_id.clone(),
                    reason,
                };
            }
        };

        let encrypted = match encrypt_aes128gcm(&plaintext, &ua_public, &auth_secret) {
            Ok(bytes) => bytes,
            Err(err) => {
                let reason = format!("encryption_error: {err}");
                let _ = self
                    .storage
                    .record_push_subscription_delivery(
                        &subscription.subscription_id,
                        false,
                        now_ms,
                        Some(&reason),
                    )
                    .await;
                return WebPushDeliveryOutcome::Failed {
                    subscription_id: subscription.subscription_id.clone(),
                    reason,
                };
            }
        };

        let vapid = match self.ensure_vapid().await {
            Ok(v) => v,
            Err(err) => {
                let reason = format!("vapid_init_error: {err}");
                let _ = self
                    .storage
                    .record_push_subscription_delivery(
                        &subscription.subscription_id,
                        false,
                        now_ms,
                        Some(&reason),
                    )
                    .await;
                return WebPushDeliveryOutcome::Failed {
                    subscription_id: subscription.subscription_id.clone(),
                    reason,
                };
            }
        };

        let now_secs = current_unix_secs();
        let auth_header = match build_vapid_authorization_header(
            vapid,
            &parsed_url,
            &self.subject,
            now_secs,
            MAX_VAPID_JWT_TTL_SECS,
        ) {
            Ok(h) => h,
            Err(err) => {
                let reason = format!("vapid_sign_error: {err}");
                return WebPushDeliveryOutcome::Failed {
                    subscription_id: subscription.subscription_id.clone(),
                    reason,
                };
            }
        };

        let response = self
            .http
            .post(parsed_url)
            .header(AUTHORIZATION, auth_header)
            .header(CONTENT_ENCODING, "aes128gcm")
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("TTL", "86400")
            .header("Urgency", "high")
            .body(encrypted)
            .send()
            .await;

        match response {
            Ok(resp) => {
                let status = resp.status();
                let code = status.as_u16();
                if status.is_success() {
                    let _ = self
                        .storage
                        .record_push_subscription_delivery(
                            &subscription.subscription_id,
                            true,
                            unix_time_ms(),
                            None,
                        )
                        .await;
                    WebPushDeliveryOutcome::Delivered
                } else if code == 410 || code == 404 {
                    if let Err(err) = self
                        .storage
                        .delete_push_subscription_by_id(&subscription.subscription_id)
                        .await
                    {
                        warn!(
                            subscription_id = %subscription.subscription_id,
                            status_code = code,
                            "failed to delete gone push subscription: {err}"
                        );
                    }
                    WebPushDeliveryOutcome::RemovedGone {
                        subscription_id: subscription.subscription_id.clone(),
                        status_code: code,
                    }
                } else {
                    let reason = format!("http_status_{code}");
                    let _ = self
                        .storage
                        .record_push_subscription_delivery(
                            &subscription.subscription_id,
                            false,
                            unix_time_ms(),
                            Some(&reason),
                        )
                        .await;
                    WebPushDeliveryOutcome::Failed {
                        subscription_id: subscription.subscription_id.clone(),
                        reason,
                    }
                }
            }
            Err(err) => {
                let reason = redact_reqwest_error(&err);
                let _ = self
                    .storage
                    .record_push_subscription_delivery(
                        &subscription.subscription_id,
                        false,
                        unix_time_ms(),
                        Some(&reason),
                    )
                    .await;
                WebPushDeliveryOutcome::Failed {
                    subscription_id: subscription.subscription_id.clone(),
                    reason,
                }
            }
        }
    }

    /// 単一補助 Webhook（Discord / Slack / ntfy）へ安全ペイロードを送信し、結果を DB へ記録する。
    pub async fn send_webhook(
        &self,
        webhook: &StoredPushWebhook,
        payload: &PushNotificationPayload,
    ) -> WebhookDeliveryOutcome {
        let webhook_id = &webhook.record.webhook_id;
        let secret = match self.load_webhook_secret(&webhook.secret_ref) {
            Ok(s) => s,
            Err(err) => {
                let reason = format!("secret_load_failed: {err}");
                let _ = self
                    .storage
                    .record_push_webhook_delivery(webhook_id, None, unix_time_ms(), Some(&reason))
                    .await;
                return WebhookDeliveryOutcome::Failed {
                    webhook_id: webhook_id.clone(),
                    status_code: None,
                    reason,
                };
            }
        };

        let parsed_url =
            match validate_outbound_https_url(&secret.url, self.allow_loopback_for_tests) {
                Ok(u) => u,
                Err(err) => {
                    let reason = format!("ssrf_blocked: {err}");
                    let _ = self
                        .storage
                        .record_push_webhook_delivery(
                            webhook_id,
                            None,
                            unix_time_ms(),
                            Some(&reason),
                        )
                        .await;
                    return WebhookDeliveryOutcome::Failed {
                        webhook_id: webhook_id.clone(),
                        status_code: None,
                        reason,
                    };
                }
            };

        let req = match webhook.record.kind {
            WebhookKind::Discord => {
                let body = json!({
                    "content": format!("**{}**\n{}", payload.title, payload.body),
                    "embeds": [
                        {
                            "title": payload.title,
                            "description": payload.body,
                            "fields": [
                                { "name": "kind", "value": payload.kind, "inline": true },
                                { "name": "attention_id", "value": payload.attention_id, "inline": true }
                            ]
                        }
                    ]
                });
                self.http.post(parsed_url).json(&body)
            }
            WebhookKind::Slack => {
                let body = json!({
                    "text": format!("[{}] {}: {}", payload.kind, payload.title, payload.body),
                });
                self.http.post(parsed_url).json(&body)
            }
            WebhookKind::Ntfy => {
                let ascii_title = make_ascii_header_title(&payload.title, &payload.kind);
                let text_body = format!("{}\n{}", payload.title, payload.body);
                let mut builder = self
                    .http
                    .post(parsed_url)
                    .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                    .header("Title", ascii_title)
                    .header("Priority", "high");
                if let Some(token) = secret.bearer_token.as_deref()
                    && !token.is_empty()
                {
                    builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
                }
                builder.body(text_body)
            }
        };

        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let code = status.as_u16();
                if status.is_success() {
                    let _ = self
                        .storage
                        .record_push_webhook_delivery(webhook_id, Some(code), unix_time_ms(), None)
                        .await;
                    WebhookDeliveryOutcome::Delivered { status_code: code }
                } else {
                    let reason = format!("http_status_{code}");
                    let _ = self
                        .storage
                        .record_push_webhook_delivery(
                            webhook_id,
                            Some(code),
                            unix_time_ms(),
                            Some(&reason),
                        )
                        .await;
                    WebhookDeliveryOutcome::Failed {
                        webhook_id: webhook_id.clone(),
                        status_code: Some(code),
                        reason,
                    }
                }
            }
            Err(err) => {
                let reason = redact_reqwest_error(&err);
                let _ = self
                    .storage
                    .record_push_webhook_delivery(webhook_id, None, unix_time_ms(), Some(&reason))
                    .await;
                WebhookDeliveryOutcome::Failed {
                    webhook_id: webhook_id.clone(),
                    status_code: None,
                    reason,
                }
            }
        }
    }

    /// 複数の Web Push 購読・補助 Webhook へ有界並列で配信する。
    async fn dispatch_targets(
        &self,
        subs: Vec<StoredPushSubscription>,
        webhooks: Vec<StoredPushWebhook>,
        payload: PushNotificationPayload,
        report: &mut PushDispatchReport,
    ) {
        enum DeliveryTaskOutcome {
            WebPush(WebPushDeliveryOutcome),
            Webhook(WebhookDeliveryOutcome),
        }

        if subs.is_empty() && webhooks.is_empty() {
            return;
        }

        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_DELIVERIES));
        let payload = Arc::new(payload);
        let mut join_set: JoinSet<DeliveryTaskOutcome> = JoinSet::new();

        for sub in subs {
            let svc = self.clone();
            let sem = Arc::clone(&semaphore);
            let payload = Arc::clone(&payload);
            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                DeliveryTaskOutcome::WebPush(svc.send_web_push(&sub, &payload).await)
            });
        }

        for wh in webhooks {
            let svc = self.clone();
            let sem = Arc::clone(&semaphore);
            let payload = Arc::clone(&payload);
            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                DeliveryTaskOutcome::Webhook(svc.send_webhook(&wh, &payload).await)
            });
        }

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(DeliveryTaskOutcome::WebPush(outcome)) => match outcome {
                    WebPushDeliveryOutcome::Delivered => {
                        report.delivered = report.delivered.saturating_add(1);
                    }
                    WebPushDeliveryOutcome::RemovedGone {
                        subscription_id, ..
                    } => {
                        report.removed_gone_ids.push(subscription_id);
                    }
                    WebPushDeliveryOutcome::Failed {
                        subscription_id,
                        reason,
                    } => {
                        report
                            .failures
                            .push(format!("push:{subscription_id}:{reason}"));
                    }
                },
                Ok(DeliveryTaskOutcome::Webhook(outcome)) => match outcome {
                    WebhookDeliveryOutcome::Delivered { .. } => {
                        report.delivered = report.delivered.saturating_add(1);
                    }
                    WebhookDeliveryOutcome::Failed {
                        webhook_id, reason, ..
                    } => {
                        report
                            .failures
                            .push(format!("webhook:{webhook_id}:{reason}"));
                    }
                },
                Err(join_err) => {
                    report
                        .failures
                        .push(format!("dispatch_task_join_error:{join_err}"));
                }
            }
        }
    }

    /// `AttentionItem` を全対象 Web Push 購読および全有効補助 Webhook へ有界並列配信する。
    pub async fn dispatch_attention(&self, item: &AttentionItem) -> PushDispatchReport {
        let payload = build_safe_push_payload(item);
        let mut report = PushDispatchReport::default();

        let subs = match self
            .storage
            .list_push_subscriptions_for_kind(item.kind)
            .await
        {
            Ok(subs) => subs,
            Err(err) => {
                report
                    .failures
                    .push(format!("storage_list_subscriptions:{err}"));
                Vec::new()
            }
        };

        let webhooks = match self.storage.list_push_webhooks().await {
            Ok(webhooks) => webhooks
                .into_iter()
                .filter(|w| w.record.enabled && w.record.enabled_kinds.contains(&item.kind))
                .collect(),
            Err(err) => {
                report.failures.push(format!("storage_list_webhooks:{err}"));
                Vec::new()
            }
        };

        self.dispatch_targets(subs, webhooks, payload, &mut report)
            .await;
        report
    }

    /// `push.test` 用の可視テスト通知を即時送信する。
    pub async fn send_test_push(
        &self,
        params: &PushTestParams,
    ) -> Result<PushDispatchReport, PushError> {
        let payload = build_test_push_payload();
        let mut report = PushDispatchReport::default();
        let mut subs = Vec::new();
        let mut webhooks = Vec::new();

        let target_specific = params.subscription_id.is_some() || params.webhook_id.is_some();

        if let Some(sub_id) = params.subscription_id.as_deref() {
            let sub = self
                .storage
                .get_push_subscription(sub_id)
                .await?
                .ok_or_else(|| {
                    PushError::NotFound(format!("push subscription not found: {sub_id}"))
                })?;
            subs.push(sub);
        }

        if let Some(wh_id) = params.webhook_id.as_deref() {
            let wh =
                self.storage.get_push_webhook(wh_id).await?.ok_or_else(|| {
                    PushError::NotFound(format!("push webhook not found: {wh_id}"))
                })?;
            webhooks.push(wh);
        }

        if !target_specific {
            subs = self.storage.list_push_subscriptions().await?;
            webhooks = self
                .storage
                .list_push_webhooks()
                .await?
                .into_iter()
                .filter(|w| w.record.enabled)
                .collect();
        }

        self.dispatch_targets(subs, webhooks, payload, &mut report)
            .await;
        Ok(report)
    }
}

/// 境界付き非同期キュー（容量 256）で Web Push / 補助 Webhook を非ブロック配信するバックグラウンドディスパッチャ。
pub struct PushDispatcher {
    tx: mpsc::Sender<AttentionItem>,
    cancel: CancellationToken,
    worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for PushDispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushDispatcher")
            .field("is_closed", &self.tx.is_closed())
            .finish()
    }
}

impl PushDispatcher {
    /// 既定容量（256）でバックグラウンドディスパッチャを起動する。
    pub fn spawn(
        service: Arc<PushService>,
        cancel: CancellationToken,
        on_subscription_removed: Option<SubscriptionRemovedCallback>,
    ) -> Self {
        Self::spawn_with_capacity(
            service,
            DEFAULT_DISPATCH_QUEUE_CAPACITY,
            cancel,
            on_subscription_removed,
        )
    }

    /// 指定容量でバックグラウンドディスパッチャを起動する。
    pub fn spawn_with_capacity(
        service: Arc<PushService>,
        capacity: usize,
        cancel: CancellationToken,
        on_subscription_removed: Option<SubscriptionRemovedCallback>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<AttentionItem>(capacity.max(1));
        let worker_cancel = cancel.clone();

        let worker = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = worker_cancel.cancelled() => {
                        debug!("push dispatcher shutting down gracefully");
                        break;
                    }
                    maybe_item = rx.recv() => {
                        let Some(item) = maybe_item else {
                            break;
                        };
                        let maybe_report = tokio::select! {
                            biased;
                            () = worker_cancel.cancelled() => {
                                debug!(
                                    attention_id = %item.attention_id,
                                    "push dispatcher cancelled during in-flight dispatch"
                                );
                                None
                            }
                            report = service.dispatch_attention(&item) => Some(report),
                        };
                        let Some(report) = maybe_report else {
                            break;
                        };
                        if let Some(cb) = &on_subscription_removed {
                            for sub_id in report.removed_gone_ids {
                                cb(sub_id, "subscription_gone".to_owned());
                            }
                        }
                        if !report.failures.is_empty() {
                            warn!(
                                attention_id = %item.attention_id,
                                failure_count = report.failures.len(),
                                "push dispatch completed with partial failures"
                            );
                        }
                    }
                }
            }
        });

        Self {
            tx,
            cancel,
            worker: Some(worker),
        }
    }

    /// `AttentionItem` を非ブロックでキューへ投入する。
    ///
    /// キュー満杯時・終了時は即座にドロップして `false` を返し、呼び出し元を一切ブロックしない。
    pub fn enqueue_attention(&self, item: AttentionItem) -> bool {
        match self.tx.try_send(item) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(dropped)) => {
                warn!(
                    attention_id = %dropped.attention_id,
                    "push dispatch queue is full; dropping notification without blocking"
                );
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// ディスパッチャをグレースフル停止する。
    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.worker.take() {
            let abort_handle = handle.abort_handle();
            if tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .is_err()
            {
                abort_handle.abort();
            }
        }
    }
}

/// 既存の VAPID 秘密鍵を `SecretStore` または `0o600` フォールバックファイルから読み込む。
enum LoadedVapidKey {
    Matched {
        keypair: VapidKeyPair,
        storage_kind: String,
        needs_meta_sync: bool,
    },
    FoundWithoutMeta {
        keypair: VapidKeyPair,
        storage_kind: String,
    },
}

enum SecretStoreKeyLookup {
    Found(VapidKeyPair),
    Missing,
    BackendUnavailable(SecretStoreError),
    OtherError(SecretStoreError),
}

fn lookup_vapid_key_in_secret_store(
    secret_store: &dyn SecretStore,
    secret_store_key: &str,
) -> SecretStoreKeyLookup {
    match secret_store.get_provider_key(secret_store_key) {
        Ok(Some(secret)) => match VapidKeyPair::from_private_key_b64url(secret.expose_secret()) {
            Ok(kp) => SecretStoreKeyLookup::Found(kp),
            Err(err) => {
                warn!("corrupted VAPID private key in secret_store: {err}");
                SecretStoreKeyLookup::Missing
            }
        },
        Ok(None) | Err(SecretStoreError::NotFound(_)) => SecretStoreKeyLookup::Missing,
        Err(err @ SecretStoreError::BackendUnavailable(_)) => {
            SecretStoreKeyLookup::BackendUnavailable(err)
        }
        Err(err) => SecretStoreKeyLookup::OtherError(err),
    }
}

fn migrate_legacy_vapid_key_to_scoped(
    secret_store: &dyn SecretStore,
    secret_store_key: &str,
    keypair: &VapidKeyPair,
) {
    if let Err(err) =
        secret_store.set_provider_key(secret_store_key, keypair.export_private_key_b64url())
    {
        warn!(
            target_key = secret_store_key,
            "failed to migrate legacy VAPID private key to scoped key: {err}"
        );
    }
}

fn lookup_vapid_key_in_file(fallback_path: &Path) -> Option<VapidKeyPair> {
    let raw = fs::read_to_string(fallback_path).ok()?;
    match VapidKeyPair::from_private_key_b64url(&raw) {
        Ok(kp) => Some(kp),
        Err(err) => {
            warn!("corrupted VAPID private key in fallback file: {err}");
            None
        }
    }
}

fn load_existing_vapid_key(
    meta: Option<&PushVapidMetaRecord>,
    secret_store: &dyn SecretStore,
    fallback_path: &Path,
    secret_store_key: &str,
) -> Result<Option<LoadedVapidKey>, PushError> {
    if let Some(meta) = meta {
        let expected_pub = meta.public_key_b64url.as_str();
        let prefer_file = meta.secret_storage_kind == "file";

        if prefer_file {
            if let Some(kp) = lookup_vapid_key_in_file(fallback_path)
                && kp.public_key_b64url() == expected_pub
            {
                return Ok(Some(LoadedVapidKey::Matched {
                    keypair: kp,
                    storage_kind: "file".to_owned(),
                    needs_meta_sync: false,
                }));
            }
            match lookup_vapid_key_in_secret_store(secret_store, secret_store_key) {
                SecretStoreKeyLookup::Found(kp) if kp.public_key_b64url() == expected_pub => {
                    return Ok(Some(LoadedVapidKey::Matched {
                        keypair: kp,
                        storage_kind: "secret_store".to_owned(),
                        needs_meta_sync: true,
                    }));
                }
                SecretStoreKeyLookup::OtherError(err) => {
                    return Err(PushError::SecretStore(err));
                }
                SecretStoreKeyLookup::Missing if secret_store_key != VAPID_SECRET_STORE_KEY => {
                    match lookup_vapid_key_in_secret_store(secret_store, VAPID_SECRET_STORE_KEY) {
                        SecretStoreKeyLookup::Found(legacy_kp)
                            if legacy_kp.public_key_b64url() == expected_pub =>
                        {
                            migrate_legacy_vapid_key_to_scoped(
                                secret_store,
                                secret_store_key,
                                &legacy_kp,
                            );
                            return Ok(Some(LoadedVapidKey::Matched {
                                keypair: legacy_kp,
                                storage_kind: "secret_store".to_owned(),
                                needs_meta_sync: true,
                            }));
                        }
                        SecretStoreKeyLookup::OtherError(err) => {
                            return Err(PushError::SecretStore(err));
                        }
                        SecretStoreKeyLookup::Found(_)
                        | SecretStoreKeyLookup::Missing
                        | SecretStoreKeyLookup::BackendUnavailable(_) => {
                            return Ok(None);
                        }
                    }
                }
                SecretStoreKeyLookup::Found(_)
                | SecretStoreKeyLookup::Missing
                | SecretStoreKeyLookup::BackendUnavailable(_) => {
                    return Ok(None);
                }
            }
        }

        // 優先ストアは secret_store
        let store_lookup = lookup_vapid_key_in_secret_store(secret_store, secret_store_key);
        if let SecretStoreKeyLookup::Found(kp) = store_lookup {
            if kp.public_key_b64url() == expected_pub {
                return Ok(Some(LoadedVapidKey::Matched {
                    keypair: kp,
                    storage_kind: "secret_store".to_owned(),
                    needs_meta_sync: meta.secret_storage_kind != "secret_store",
                }));
            }
            // secret_store に別鍵が入っている場合は代替ファイルに一致鍵が無いか確認する
            if let Some(file_kp) = lookup_vapid_key_in_file(fallback_path)
                && file_kp.public_key_b64url() == expected_pub
            {
                return Ok(Some(LoadedVapidKey::Matched {
                    keypair: file_kp,
                    storage_kind: "file".to_owned(),
                    needs_meta_sync: true,
                }));
            }
            return Ok(None);
        }

        // 既存 DB かつスコープ鍵が Missing の場合のみ、後方互換としてレガシー鍵を確認し移行保存する
        let legacy_lookup = if matches!(store_lookup, SecretStoreKeyLookup::Missing)
            && secret_store_key != VAPID_SECRET_STORE_KEY
        {
            let lookup = lookup_vapid_key_in_secret_store(secret_store, VAPID_SECRET_STORE_KEY);
            if let SecretStoreKeyLookup::Found(legacy_kp) = &lookup
                && legacy_kp.public_key_b64url() == expected_pub
            {
                let kp = legacy_kp.clone();
                migrate_legacy_vapid_key_to_scoped(secret_store, secret_store_key, &kp);
                return Ok(Some(LoadedVapidKey::Matched {
                    keypair: kp,
                    storage_kind: "secret_store".to_owned(),
                    needs_meta_sync: meta.secret_storage_kind != "secret_store",
                }));
            }
            Some(lookup)
        } else {
            None
        };

        // secret_store から取得できなかった場合、まず代替ファイルに一致鍵が無いか確認する
        if let Some(file_kp) = lookup_vapid_key_in_file(fallback_path)
            && file_kp.public_key_b64url() == expected_pub
        {
            return Ok(Some(LoadedVapidKey::Matched {
                keypair: file_kp,
                storage_kind: "file".to_owned(),
                needs_meta_sync: true,
            }));
        }

        if let Some(
            SecretStoreKeyLookup::BackendUnavailable(err) | SecretStoreKeyLookup::OtherError(err),
        ) = legacy_lookup
        {
            return Err(PushError::SecretStore(err));
        }

        return match store_lookup {
            SecretStoreKeyLookup::BackendUnavailable(err)
            | SecretStoreKeyLookup::OtherError(err) => Err(PushError::SecretStore(err)),
            SecretStoreKeyLookup::Missing | SecretStoreKeyLookup::Found(_) => Ok(None),
        };
    }

    // meta 未作成（新規 DB）時は指定された secret_store_key のみを参照し、レガシー鍵には一切触れない
    match lookup_vapid_key_in_secret_store(secret_store, secret_store_key) {
        SecretStoreKeyLookup::Found(kp) => Ok(Some(LoadedVapidKey::FoundWithoutMeta {
            keypair: kp,
            storage_kind: "secret_store".to_owned(),
        })),
        SecretStoreKeyLookup::Missing | SecretStoreKeyLookup::BackendUnavailable(_) => {
            if let Some(kp) = lookup_vapid_key_in_file(fallback_path) {
                Ok(Some(LoadedVapidKey::FoundWithoutMeta {
                    keypair: kp,
                    storage_kind: "file".to_owned(),
                }))
            } else {
                Ok(None)
            }
        }
        SecretStoreKeyLookup::OtherError(err) => {
            if let Some(kp) = lookup_vapid_key_in_file(fallback_path) {
                Ok(Some(LoadedVapidKey::FoundWithoutMeta {
                    keypair: kp,
                    storage_kind: "file".to_owned(),
                }))
            } else {
                Err(PushError::SecretStore(err))
            }
        }
    }
}

fn persist_vapid_private_key(
    keypair: &VapidKeyPair,
    secret_store: &dyn SecretStore,
    fallback_path: &Path,
    secret_store_key: &str,
) -> Result<String, PushError> {
    let secret = keypair.export_private_key_b64url();
    match secret_store.set_provider_key(secret_store_key, secret.clone()) {
        Ok(()) => {
            if let Err(err) = fs::remove_file(fallback_path)
                && err.kind() != io::ErrorKind::NotFound
            {
                warn!(
                    path = %fallback_path.display(),
                    "failed to remove stale fallback VAPID key file: {err}"
                );
            }
            Ok("secret_store".to_owned())
        }
        Err(SecretStoreError::BackendUnavailable(_)) => {
            write_atomic_file(fallback_path, secret.expose_secret().as_bytes())?;
            Ok("file".to_owned())
        }
        Err(err) => Err(PushError::SecretStore(err)),
    }
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn make_ascii_header_title(title: &str, kind: &str) -> HeaderValue {
    let is_safe_ascii = !title.is_empty()
        && title.len() <= 128
        && title.bytes().all(|b| (0x20..=0x7e).contains(&b));
    if is_safe_ascii && let Ok(val) = HeaderValue::from_str(title) {
        return val;
    }
    let brand = BrandConfig::load();
    let brand_ascii: String = brand
        .app_name
        .chars()
        .filter(|c| c.is_ascii() && (0x20..=0x7e).contains(&(*c as u32)))
        .collect();
    let fallback = if brand_ascii.is_empty() {
        format!("Attention ({kind})")
    } else {
        format!("{brand_ascii} Attention ({kind})")
    };
    HeaderValue::from_str(&fallback)
        .unwrap_or_else(|_| HeaderValue::from_static("Attention Notification"))
}

fn is_ssrf_blocked_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = current {
        if e.downcast_ref::<SsrfBlockedDnsError>().is_some() {
            return true;
        }
        current = e.source();
    }
    false
}

/// `reqwest::Error` から秘密 URL（トークン含有）を除いた安全なエラー分類文字列を生成する。
fn redact_reqwest_error(err: &reqwest::Error) -> String {
    if is_ssrf_blocked_error(err) {
        "ssrf_blocked".to_owned()
    } else if err.is_timeout() {
        "request_timeout".to_owned()
    } else if err.is_redirect() {
        "redirect_blocked".to_owned()
    } else if err.is_connect() {
        "connect_failed".to_owned()
    } else if let Some(status) = err.status() {
        format!("http_status_{}", status.as_u16())
    } else {
        "http_transport_error".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc8291_appendix_a_中間鍵導出と暗号文が公式テストベクタと完全一致する() {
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
        let as_public = URL_SAFE_NO_PAD
            .decode("BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8")
            .unwrap();
        let auth_secret = URL_SAFE_NO_PAD.decode("BTBZMqHH6r4Tts7J_aSIgg").unwrap();
        let salt_vec = URL_SAFE_NO_PAD.decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap();
        let salt: [u8; 16] = salt_vec.try_into().unwrap();

        let ecdh_secret = URL_SAFE_NO_PAD
            .decode("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs")
            .unwrap();
        let (cek, nonce) = derive_aes128gcm_key_and_nonce(
            &ecdh_secret,
            &auth_secret,
            &ua_public,
            &as_public,
            &salt,
        )
        .unwrap();
        assert_eq!(URL_SAFE_NO_PAD.encode(cek), "oIhVW04MRdy2XN9CiKLxTg");
        assert_eq!(URL_SAFE_NO_PAD.encode(nonce), "4h_95klXJ5E_qnoN");

        let encrypted = encrypt_aes128gcm_with_ephemeral(
            plaintext,
            &ua_public,
            &auth_secret,
            &as_private,
            &salt,
        )
        .unwrap();

        let expected = URL_SAFE_NO_PAD
            .decode(
                "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
            )
            .unwrap();
        assert_eq!(encrypted.len(), 144);
        assert_eq!(encrypted, expected);

        let decrypted = decrypt_aes128gcm(&encrypted, &ua_private, &auth_secret).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn 秘密パターンマスクと80文字utf8安全切り詰めが機能する() {
        let raw = "Bearer eyJabc123 sk-live-secret999 ghp_abcdef123456 AKIAIOSFODNN7EXAMPLE AIzaSyTestKey123456 API_TOKEN=tok123 DB_PASSWORD=pw999";
        let redacted = redact_sensitive_text(raw);
        for leak in [
            "eyJabc123",
            "sk-live-secret999",
            "ghp_abcdef123456",
            "AKIAIOSFODNN7EXAMPLE",
            "AIzaSyTestKey123456",
            "tok123",
            "pw999",
        ] {
            assert!(
                !redacted.contains(leak),
                "secret leaked in redacted text: {leak} -> {redacted}"
            );
        }
        assert!(redacted.contains("[REDACTED]"));

        let long_jp = "あ".repeat(120);
        let truncated = sanitize_and_truncate_body(&long_jp, 80);
        assert_eq!(truncated.chars().count(), 80);
        assert!(truncated.ends_with('\u{2026}'));
    }

    #[test]
    fn redact_sensitive_text_5パターンすべてを網羅マスクし正常語句を誤検出しない() {
        // 1. ハイフン付きキー名・AUTHORIZATION / JWT / PRIVATE
        let p1 = "x-api-key=secret_h1 api-key=secret_h2 Authorization: secret_auth jwt=secret_jwt private-key=secret_priv";
        let r1 = redact_sensitive_text(p1);
        for leak in [
            "secret_h1",
            "secret_h2",
            "secret_auth",
            "secret_jwt",
            "secret_priv",
        ] {
            assert!(!r1.contains(leak), "pattern1 leaked {leak}: {r1}");
        }

        // 2. Bearer / Basic および Authorization: Basic / Bearer
        let p2 = "Bearer tok_b1 Basic dXNlcjpwYXNz Authorization: Basic YWRtaW46c2VjcmV0 Authorization: Bearer tok_b2";
        let r2 = redact_sensitive_text(p2);
        for leak in ["tok_b1", "dXNlcjpwYXNz", "YWRtaW46c2VjcmV0", "tok_b2"] {
            assert!(!r2.contains(leak), "pattern2 leaked {leak}: {r2}");
        }

        // 3. URL userinfo と ?/&/; クエリ分割
        let p3 = "https://user:supersecret@example.com/hook?foo=bar&api_key=secret123;x-api-key=secret456 foo=bar&token=secret789";
        let r3 = redact_sensitive_text(p3);
        for leak in ["supersecret", "secret123", "secret456", "secret789"] {
            assert!(!r3.contains(leak), "pattern3 leaked {leak}: {r3}");
        }
        assert!(r3.contains("https://[REDACTED]@example.com/hook?foo=bar&api_key=[REDACTED]"));
        assert!(r3.contains("foo=bar&token=[REDACTED]"));

        // 4. 日本語無空白連結・トークン内任意位置の既知秘密プレフィックス（全種 + eyJ JWT）
        let p4 = "APIキーはsk-live-secret999です 鍵ghp_111111とgho_222222とghu_333333とghs_444444とgithub_pat_555555 AWSはAKIAIOSFODNN7EXAMPLE GoogleはAIzaSyTestKey123456 Slackはxoxb-111/xoxp-222/xoxa-333/xoxr-444/xoxs-555 JWTはeyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig999です";
        let r4 = redact_sensitive_text(p4);
        for leak in [
            "sk-live-secret999",
            "ghp_111111",
            "gho_222222",
            "ghu_333333",
            "ghs_444444",
            "github_pat_555555",
            "AKIAIOSFODNN7EXAMPLE",
            "AIzaSyTestKey123456",
            "xoxb-111",
            "xoxp-222",
            "xoxa-333",
            "xoxr-444",
            "xoxs-555",
            "eyJhbGciOiJIUzI1NiJ9",
            "sig999",
        ] {
            assert!(!r4.contains(leak), "pattern4 leaked {leak}: {r4}");
        }
        assert!(r4.contains("APIキーは[REDACTED]です"));

        // 5. 通常語句の誤検出防止（task-runner は sk- を含むが先頭境界が英数字なので維持）
        let safe = "task-runner status=ok view=triage";
        assert_eq!(redact_sensitive_text(safe), safe);
    }

    #[test]
    fn build_safe_push_payloadのattention_idがパーセントエンコードされクエリ注入を防止する() {
        let item = AttentionItem {
            attention_id: "att&evil=1#frag?q=2%20 space".to_owned(),
            workspace_id: "ws_1".to_owned(),
            session_id: "sess_1".to_owned(),
            turn_id: None,
            kind: AttentionKind::ClarificationQuestion,
            status: nexum_contracts::AttentionStatus::Pending,
            title: "確認".to_owned(),
            description: None,
            payload_json: None,
            options: Vec::new(),
            blocked_downstream_count: 0,
            resolution_summary: None,
            created_at_ms: 0,
            resolved_at_ms: None,
        };
        let payload = build_safe_push_payload(&item);
        let parsed = Url::parse(&format!("https://placeholder.invalid{}", payload.url)).unwrap();
        assert!(parsed.fragment().is_none());
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs,
            vec![
                ("view".to_owned(), "triage".to_owned()),
                (
                    "attention".to_owned(),
                    "att&evil=1#frag?q=2%20 space".to_owned()
                ),
            ]
        );
        let brand = BrandConfig::load();
        assert!(
            payload
                .tag
                .starts_with(&format!("{}-attention-", brand.cli_name))
        );
    }

    #[test]
    fn encrypt_aes128gcm_with_ephemeralの4079b成功と4080bエラー境界を検証する() {
        let ua_sk = generate_p256_secret_key().unwrap();
        let ua_pub = ua_sk.public_key().to_sec1_point(false);
        let as_sk = generate_p256_secret_key().unwrap();
        let auth = [0x42u8; 16];
        let salt = [0x24u8; 16];

        let max_plain = vec![b'A'; MAX_AES128GCM_PLAINTEXT_BYTES];
        let encrypted = encrypt_aes128gcm_with_ephemeral(
            &max_plain,
            ua_pub.as_bytes(),
            &auth,
            as_sk.to_bytes().as_slice(),
            &salt,
        )
        .expect("4079B plaintext must succeed");
        let decrypted = decrypt_aes128gcm(&encrypted, ua_sk.to_bytes().as_slice(), &auth).unwrap();
        assert_eq!(decrypted, max_plain);

        let too_large = vec![b'A'; MAX_AES128GCM_PLAINTEXT_BYTES + 1];
        let err = encrypt_aes128gcm_with_ephemeral(
            &too_large,
            ua_pub.as_bytes(),
            &auth,
            as_sk.to_bytes().as_slice(),
            &salt,
        )
        .unwrap_err();
        assert!(matches!(err, PushError::InvalidInput(_)));
        assert_eq!(err.error_code(), ErrorCode::InvalidParams);
    }

    #[test]
    fn decode_and_validate_subscription_keysが不正p256dhと不正authを拒否する() {
        let valid_sk = generate_p256_secret_key().unwrap();
        let valid_pub_b64 = URL_SAFE_NO_PAD.encode(valid_sk.public_key().to_sec1_point(false));
        let valid_auth_b64 = URL_SAFE_NO_PAD.encode([0x11u8; 16]);

        // 正常系
        assert!(decode_and_validate_subscription_keys(&valid_pub_b64, &valid_auth_b64).is_ok());

        // 曲線外の 65B 点（0x04 + 全 0x00）
        let mut off_curve = [0u8; 65];
        off_curve[0] = 0x04;
        assert!(matches!(
            decode_and_validate_subscription_keys(
                &URL_SAFE_NO_PAD.encode(off_curve),
                &valid_auth_b64
            ),
            Err(PushError::InvalidInput(_))
        ));

        // 圧縮 33B 公開鍵
        let compressed_b64 = URL_SAFE_NO_PAD.encode(valid_sk.public_key().to_sec1_point(true));
        assert!(matches!(
            decode_and_validate_subscription_keys(&compressed_b64, &valid_auth_b64),
            Err(PushError::InvalidInput(_))
        ));

        // 長さ不正 p256dh (64B)
        assert!(matches!(
            decode_and_validate_subscription_keys(
                &URL_SAFE_NO_PAD.encode([0x04u8; 64]),
                &valid_auth_b64
            ),
            Err(PushError::InvalidInput(_))
        ));

        // 不正 auth (15B / 17B)
        assert!(matches!(
            decode_and_validate_subscription_keys(
                &valid_pub_b64,
                &URL_SAFE_NO_PAD.encode([0x11u8; 15])
            ),
            Err(PushError::InvalidInput(_))
        ));
        assert!(matches!(
            decode_and_validate_subscription_keys(
                &valid_pub_b64,
                &URL_SAFE_NO_PAD.encode([0x11u8; 17])
            ),
            Err(PushError::InvalidInput(_))
        ));
    }

    #[test]
    fn ntfyヘッダタイトルのcrlfおよび日本語がbrand由来の安全asciiへフォールバックする() {
        let brand = BrandConfig::load();
        let expected_fallback = format!("{} Attention (tool_approval)", brand.app_name);

        let jp = make_ascii_header_title("ツール実行の承認が必要です", "tool_approval");
        assert_eq!(jp.to_str().unwrap(), expected_fallback);

        let crlf = make_ascii_header_title("Hello\r\nX-Injected: evil", "tool_approval");
        assert_eq!(crlf.to_str().unwrap(), expected_fallback);

        let ascii_ok = make_ascii_header_title("Approval Required", "tool_approval");
        assert_eq!(ascii_ok.to_str().unwrap(), "Approval Required");
    }

    #[test]
    fn rfc8292_vapid_subject検証とerror_code写像とwebhook_secret_ref非衝突を確認する() {
        assert!(validate_vapid_subject(&default_vapid_subject()).is_ok());
        assert!(validate_vapid_subject("https://example.com/push").is_ok());
        assert!(validate_vapid_subject("mailto:ops@example.com").is_ok());

        for invalid in [
            "",
            "http://example.com",
            "push@example.com",
            "mailto:invalid",
            "mailto:a @b.com",
            "https://",
        ] {
            let err = validate_vapid_subject(invalid).unwrap_err();
            assert!(matches!(err, PushError::InvalidInput(_)));
            assert_eq!(err.error_code(), ErrorCode::InvalidParams);
        }

        // PushError::error_code 網羅
        assert_eq!(
            PushError::SecretStore(SecretStoreError::BackendUnavailable("down".to_owned()))
                .error_code(),
            ErrorCode::SecretStoreUnavailable
        );
        assert_eq!(
            PushError::SecretStore(SecretStoreError::NotFound("missing".to_owned())).error_code(),
            ErrorCode::SecretNotConfigured
        );
        assert_eq!(
            PushError::SecretStore(SecretStoreError::InvalidProviderId("bad".to_owned()))
                .error_code(),
            ErrorCode::InvalidParams
        );
        assert_eq!(
            PushError::SecretStore(SecretStoreError::Internal("boom".to_owned())).error_code(),
            ErrorCode::InternalError
        );
        assert_eq!(
            PushError::SsrfBlocked("private".to_owned()).error_code(),
            ErrorCode::SsrfBlocked
        );
        assert_eq!(
            PushError::NotFound("id".to_owned()).error_code(),
            ErrorCode::NotFound
        );
        assert_eq!(
            PushError::Storage("db".to_owned()).error_code(),
            ErrorCode::DbOperationFailed
        );

        // webhook_secret_ref: 長 ID・記号違い非衝突 & validate_provider_id 準拠
        let long_prefix = "a".repeat(80);
        let ref_long_1 = webhook_secret_ref(&format!("{long_prefix}_1"));
        let ref_long_2 = webhook_secret_ref(&format!("{long_prefix}_2"));
        assert_ne!(ref_long_1, ref_long_2);
        assert!(ref_long_1.len() <= 64);
        assert!(ref_long_2.len() <= 64);
        assert!(nexum_core::secrets::validate_provider_id(&ref_long_1).is_ok());
        assert!(nexum_core::secrets::validate_provider_id(&ref_long_2).is_ok());

        let ref_sym_dot = webhook_secret_ref("wh.alpha");
        let ref_sym_slash = webhook_secret_ref("wh/alpha");
        let ref_sym_under = webhook_secret_ref("wh_alpha");
        assert_ne!(ref_sym_dot, ref_sym_slash);
        assert_ne!(ref_sym_dot, ref_sym_under);
        assert_ne!(ref_sym_slash, ref_sym_under);
        assert!(nexum_core::secrets::validate_provider_id(&ref_sym_dot).is_ok());
    }

    #[tokio::test]
    async fn ssrf_guarding_resolverがプライベートip解決を遮断しredact_reqwest_errorがssrf_blockedを返す()
     {
        let resolver = SsrfGuardingResolver {
            allow_loopback_for_tests: false,
        };
        for ip in [
            "127.0.0.1:443",
            "10.0.0.1:443",
            "192.168.1.10:443",
            "169.254.169.254:443",
        ] {
            let addr: SocketAddr = ip.parse().unwrap();
            assert!(
                resolver.validate_addrs(&[addr]).is_err(),
                "expected private IP {ip} to be blocked"
            );
        }

        // reqwest::Client 経由で localhost 解決を遮断し redact_reqwest_error が "ssrf_blocked" になることを検証
        let client = build_http_client(Duration::from_secs(2), false).unwrap();
        let err = client
            .post("https://localhost/push")
            .send()
            .await
            .unwrap_err();
        assert_eq!(redact_reqwest_error(&err), "ssrf_blocked");
    }
}
