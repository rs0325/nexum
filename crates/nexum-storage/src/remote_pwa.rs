//! M5 SQLite 永続化実装（QR ペアリング・WebAuthn Passkey・リモートセッション・VAPID Push・Webhook・セッション移植）。

use std::fmt;

use futures_util::TryStreamExt;
use nexum_contracts::{
    AttentionKind, ImportContinuationMode, ImportSourceKind, ImportedSessionRecord,
    PasskeyDeviceRecord, PersistedSessionEvent, PushWebhookRecord, SessionSummary, WebhookKind,
};
use sqlx::FromRow;

use crate::{SqliteStorage, StorageError, i64_to_u64, session_status_to_str, u64_to_i64};

/// WebAuthn セレモニー種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebAuthnCeremonyKind {
    Register,
    Login,
}

impl WebAuthnCeremonyKind {
    /// SQLite 保存用の安定文字列識別子。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Login => "login",
        }
    }

    fn from_db_str(raw: &str) -> Result<Self, StorageError> {
        match raw {
            "register" => Ok(Self::Register),
            "login" => Ok(Self::Login),
            other => Err(StorageError::InvalidData(format!(
                "unknown webauthn ceremony_kind: {other}"
            ))),
        }
    }
}

/// 新規 QR ペアリングトークン登録入力（生トークンではなく SHA-256 のみ保持）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPairingToken {
    pub pairing_id: String,
    pub token_sha256: String,
    pub rp_id: String,
    pub rp_origin: String,
    pub device_label_hint: Option<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

/// 永続化されたペアリングトークンレコード。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingTokenRecord {
    pub pairing_id: String,
    pub token_sha256: String,
    pub rp_id: String,
    pub rp_origin: String,
    pub device_label_hint: Option<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub redeemed_at_ms: Option<u64>,
    pub registration_ticket_sha256: Option<String>,
    pub ticket_expires_at_ms: Option<u64>,
    pub ticket_consumed_at_ms: Option<u64>,
    pub completed_device_id: Option<String>,
}

/// 新規 WebAuthn Challenge 登録入力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWebAuthnChallenge {
    pub challenge_id: String,
    pub ceremony_kind: WebAuthnCeremonyKind,
    pub challenge_b64url: String,
    pub rp_id: String,
    pub rp_origin: String,
    pub pairing_id: Option<String>,
    pub user_handle: String,
    pub device_name: Option<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

/// 永続化された WebAuthn Challenge レコード。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebAuthnChallengeRecord {
    pub challenge_id: String,
    pub ceremony_kind: WebAuthnCeremonyKind,
    pub challenge_b64url: String,
    pub rp_id: String,
    pub rp_origin: String,
    pub pairing_id: Option<String>,
    pub user_handle: String,
    pub device_name: Option<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub consumed_at_ms: Option<u64>,
}

/// 新規 Passkey 資格情報登録入力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPasskeyCredential {
    pub device_id: String,
    pub credential_id: String,
    pub user_handle: String,
    pub public_key_cose: Vec<u8>,
    pub public_key_sec1: Vec<u8>,
    pub sign_count: u32,
    pub aaguid: String,
    pub transports: Vec<String>,
    pub device_name: String,
    pub rp_id: String,
    pub created_at_ms: u64,
}

/// 永続化された Passkey 資格情報レコード（公開鍵バイト列含む）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasskeyCredentialRecord {
    pub device_id: String,
    pub credential_id: String,
    pub user_handle: String,
    pub public_key_cose: Vec<u8>,
    pub public_key_sec1: Vec<u8>,
    pub sign_count: u32,
    pub aaguid: String,
    pub transports: Vec<String>,
    pub device_name: String,
    pub rp_id: String,
    pub created_at_ms: u64,
    pub last_used_at_ms: Option<u64>,
    pub revoked_at_ms: Option<u64>,
}

/// Passkey 認証時の `sign_count` 単調性検証・更新結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasskeySignCountUpdate {
    Updated,
    CloneDetected { stored: u32, received: u32 },
    NotFoundOrRevoked,
}

/// 端末一括失効の原子的実行結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokePasskeyDeviceOutcome {
    pub revoked: bool,
    pub revoked_session_ids: Vec<String>,
    pub removed_subscription_ids: Vec<String>,
    pub removed_subscription_count: u32,
}

/// 新規リモートセッション登録入力（生 Cookie 値ではなく SHA-256 のみ保持）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRemoteSession {
    pub remote_session_id: String,
    pub session_token_sha256: String,
    pub device_id: String,
    pub created_at_ms: u64,
    pub last_seen_at_ms: u64,
    pub expires_at_ms: u64,
}

/// 永続化されたリモートセッションレコード。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSessionRecord {
    pub remote_session_id: String,
    pub session_token_sha256: String,
    pub device_id: String,
    pub created_at_ms: u64,
    pub last_seen_at_ms: u64,
    pub expires_at_ms: u64,
    pub revoked_at_ms: Option<u64>,
}

/// VAPID 公開メタデータ（秘密鍵は `SecretStore` へ分離保持）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushVapidMetaRecord {
    pub public_key_b64url: String,
    pub subject: String,
    pub secret_storage_kind: String,
    pub created_at_ms: u64,
    pub rotated_at_ms: u64,
}

/// Web Push 購読 Upsert 入力（`endpoint` / `auth_b64url` は `Debug` でマスク）。
#[derive(Clone, PartialEq, Eq)]
pub struct UpsertPushSubscription {
    pub subscription_id: String,
    pub device_id: Option<String>,
    pub endpoint: String,
    pub p256dh_b64url: String,
    pub auth_b64url: String,
    pub enabled_kinds: Vec<AttentionKind>,
    pub now_ms: u64,
}

impl fmt::Debug for UpsertPushSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpsertPushSubscription")
            .field("subscription_id", &self.subscription_id)
            .field("device_id", &self.device_id)
            .field("endpoint", &"[redacted]")
            .field("p256dh_b64url", &self.p256dh_b64url)
            .field("auth_b64url", &"[redacted]")
            .field("enabled_kinds", &self.enabled_kinds)
            .field("now_ms", &self.now_ms)
            .finish()
    }
}

/// 永続化された Web Push 購読レコード（送信用の生 endpoint / p256dh / auth を含む内部型、`Debug` はマスク）。
#[derive(Clone, PartialEq, Eq)]
pub struct StoredPushSubscription {
    pub subscription_id: String,
    pub device_id: Option<String>,
    pub endpoint: String,
    pub p256dh_b64url: String,
    pub auth_b64url: String,
    pub enabled_kinds: Vec<AttentionKind>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub last_success_at_ms: Option<u64>,
    pub last_failure_reason: Option<String>,
    pub consecutive_failures: u32,
}

impl fmt::Debug for StoredPushSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredPushSubscription")
            .field("subscription_id", &self.subscription_id)
            .field("device_id", &self.device_id)
            .field("endpoint", &"[redacted]")
            .field("p256dh_b64url", &self.p256dh_b64url)
            .field("auth_b64url", &"[redacted]")
            .field("enabled_kinds", &self.enabled_kinds)
            .field("created_at_ms", &self.created_at_ms)
            .field("updated_at_ms", &self.updated_at_ms)
            .field("last_success_at_ms", &self.last_success_at_ms)
            .field("last_failure_reason", &self.last_failure_reason)
            .field("consecutive_failures", &self.consecutive_failures)
            .finish()
    }
}

/// 補助 Webhook Upsert 入力（生 URL は含めずマスク済み URL と `secret_ref` のみ）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertPushWebhook {
    pub webhook_id: String,
    pub kind: WebhookKind,
    pub name: String,
    pub masked_url: String,
    pub secret_ref: String,
    pub enabled: bool,
    pub enabled_kinds: Vec<AttentionKind>,
    pub now_ms: u64,
}

/// 永続化された補助 Webhook レコード（`secret_ref` 付き内部型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPushWebhook {
    pub record: PushWebhookRecord,
    pub secret_ref: String,
}

/// `import_session_atomic` で投入する単一メッセージ行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSessionMessageInput {
    pub turn_id: String,
    pub role: String,
    pub content: String,
    pub seq_id: u64,
    pub created_at_ms: u64,
}

/// `import_session_atomic` の原子的投入入力。
#[derive(Debug, Clone, PartialEq)]
pub struct ImportSessionAtomicInput {
    pub session: SessionSummary,
    pub events: Vec<PersistedSessionEvent>,
    pub messages: Vec<ImportSessionMessageInput>,
    pub import_record: ImportedSessionRecord,
    pub self_handover_upto_seq_id: Option<u64>,
    pub continuation_mode: ImportContinuationMode,
    pub source_provider_hint: Option<String>,
}

/// `session_messages` の読み出し行（`session.fork` の親会話引き継ぎコンテキスト構築用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessageEntry {
    pub message_id: i64,
    pub session_id: String,
    pub turn_id: String,
    pub role: String,
    pub content: String,
    pub seq_id: u64,
    pub created_at_ms: u64,
}

// =========================================================================
// SQLx 内部 Row 定義
// =========================================================================

#[derive(FromRow)]
struct PairingTokenRow {
    pairing_id: String,
    token_sha256: String,
    rp_id: String,
    rp_origin: String,
    device_label_hint: Option<String>,
    created_at_ms: i64,
    expires_at_ms: i64,
    redeemed_at_ms: Option<i64>,
    registration_ticket_sha256: Option<String>,
    ticket_expires_at_ms: Option<i64>,
    ticket_consumed_at_ms: Option<i64>,
    completed_device_id: Option<String>,
}

impl TryFrom<PairingTokenRow> for PairingTokenRecord {
    type Error = StorageError;

    fn try_from(row: PairingTokenRow) -> Result<Self, Self::Error> {
        Ok(Self {
            pairing_id: row.pairing_id,
            token_sha256: row.token_sha256,
            rp_id: row.rp_id,
            rp_origin: row.rp_origin,
            device_label_hint: row.device_label_hint,
            created_at_ms: i64_to_u64(row.created_at_ms, "pairing.created_at_ms")?,
            expires_at_ms: i64_to_u64(row.expires_at_ms, "pairing.expires_at_ms")?,
            redeemed_at_ms: row
                .redeemed_at_ms
                .map(|v| i64_to_u64(v, "pairing.redeemed_at_ms"))
                .transpose()?,
            registration_ticket_sha256: row.registration_ticket_sha256,
            ticket_expires_at_ms: row
                .ticket_expires_at_ms
                .map(|v| i64_to_u64(v, "pairing.ticket_expires_at_ms"))
                .transpose()?,
            ticket_consumed_at_ms: row
                .ticket_consumed_at_ms
                .map(|v| i64_to_u64(v, "pairing.ticket_consumed_at_ms"))
                .transpose()?,
            completed_device_id: row.completed_device_id,
        })
    }
}

#[derive(FromRow)]
struct WebAuthnChallengeRow {
    challenge_id: String,
    ceremony_kind: String,
    challenge_b64url: String,
    rp_id: String,
    rp_origin: String,
    pairing_id: Option<String>,
    user_handle: String,
    device_name: Option<String>,
    created_at_ms: i64,
    expires_at_ms: i64,
    consumed_at_ms: Option<i64>,
}

impl TryFrom<WebAuthnChallengeRow> for WebAuthnChallengeRecord {
    type Error = StorageError;

    fn try_from(row: WebAuthnChallengeRow) -> Result<Self, Self::Error> {
        Ok(Self {
            challenge_id: row.challenge_id,
            ceremony_kind: WebAuthnCeremonyKind::from_db_str(&row.ceremony_kind)?,
            challenge_b64url: row.challenge_b64url,
            rp_id: row.rp_id,
            rp_origin: row.rp_origin,
            pairing_id: row.pairing_id,
            user_handle: row.user_handle,
            device_name: row.device_name,
            created_at_ms: i64_to_u64(row.created_at_ms, "challenge.created_at_ms")?,
            expires_at_ms: i64_to_u64(row.expires_at_ms, "challenge.expires_at_ms")?,
            consumed_at_ms: row
                .consumed_at_ms
                .map(|v| i64_to_u64(v, "challenge.consumed_at_ms"))
                .transpose()?,
        })
    }
}

#[derive(FromRow)]
struct PasskeyCredentialRow {
    device_id: String,
    credential_id: String,
    user_handle: String,
    public_key_cose: Vec<u8>,
    public_key_sec1: Vec<u8>,
    sign_count: i64,
    aaguid: String,
    transports_json: String,
    device_name: String,
    rp_id: String,
    created_at_ms: i64,
    last_used_at_ms: Option<i64>,
    revoked_at_ms: Option<i64>,
}

impl TryFrom<PasskeyCredentialRow> for PasskeyCredentialRecord {
    type Error = StorageError;

    fn try_from(row: PasskeyCredentialRow) -> Result<Self, Self::Error> {
        let sign_count = u32::try_from(row.sign_count).map_err(|_| {
            StorageError::InvalidData(format!("invalid passkey sign_count: {}", row.sign_count))
        })?;
        let transports: Vec<String> = serde_json::from_str(&row.transports_json)?;
        Ok(Self {
            device_id: row.device_id,
            credential_id: row.credential_id,
            user_handle: row.user_handle,
            public_key_cose: row.public_key_cose,
            public_key_sec1: row.public_key_sec1,
            sign_count,
            aaguid: row.aaguid,
            transports,
            device_name: row.device_name,
            rp_id: row.rp_id,
            created_at_ms: i64_to_u64(row.created_at_ms, "passkey.created_at_ms")?,
            last_used_at_ms: row
                .last_used_at_ms
                .map(|v| i64_to_u64(v, "passkey.last_used_at_ms"))
                .transpose()?,
            revoked_at_ms: row
                .revoked_at_ms
                .map(|v| i64_to_u64(v, "passkey.revoked_at_ms"))
                .transpose()?,
        })
    }
}

#[derive(FromRow)]
struct PasskeyDeviceSummaryRow {
    device_id: String,
    device_name: String,
    rp_id: String,
    aaguid: String,
    transports_json: String,
    created_at_ms: i64,
    last_used_at_ms: Option<i64>,
    revoked_at_ms: Option<i64>,
    active_session_count: i64,
}

impl TryFrom<PasskeyDeviceSummaryRow> for PasskeyDeviceRecord {
    type Error = StorageError;

    fn try_from(row: PasskeyDeviceSummaryRow) -> Result<Self, Self::Error> {
        let transports: Vec<String> = serde_json::from_str(&row.transports_json)?;
        let active_session_count = u32::try_from(row.active_session_count).unwrap_or(u32::MAX);
        Ok(Self {
            device_id: row.device_id,
            device_name: row.device_name,
            rp_id: row.rp_id,
            aaguid: row.aaguid,
            transports,
            created_at_ms: i64_to_u64(row.created_at_ms, "passkey.created_at_ms")?,
            last_used_at_ms: row
                .last_used_at_ms
                .map(|v| i64_to_u64(v, "passkey.last_used_at_ms"))
                .transpose()?,
            revoked_at_ms: row
                .revoked_at_ms
                .map(|v| i64_to_u64(v, "passkey.revoked_at_ms"))
                .transpose()?,
            active_session_count,
        })
    }
}

#[derive(FromRow)]
struct RemoteSessionRow {
    remote_session_id: String,
    session_token_sha256: String,
    device_id: String,
    created_at_ms: i64,
    last_seen_at_ms: i64,
    expires_at_ms: i64,
    revoked_at_ms: Option<i64>,
}

impl TryFrom<RemoteSessionRow> for RemoteSessionRecord {
    type Error = StorageError;

    fn try_from(row: RemoteSessionRow) -> Result<Self, Self::Error> {
        Ok(Self {
            remote_session_id: row.remote_session_id,
            session_token_sha256: row.session_token_sha256,
            device_id: row.device_id,
            created_at_ms: i64_to_u64(row.created_at_ms, "remote_session.created_at_ms")?,
            last_seen_at_ms: i64_to_u64(row.last_seen_at_ms, "remote_session.last_seen_at_ms")?,
            expires_at_ms: i64_to_u64(row.expires_at_ms, "remote_session.expires_at_ms")?,
            revoked_at_ms: row
                .revoked_at_ms
                .map(|v| i64_to_u64(v, "remote_session.revoked_at_ms"))
                .transpose()?,
        })
    }
}

#[derive(FromRow)]
struct PushVapidMetaRow {
    public_key_b64url: String,
    subject: String,
    secret_storage_kind: String,
    created_at_ms: i64,
    rotated_at_ms: i64,
}

impl TryFrom<PushVapidMetaRow> for PushVapidMetaRecord {
    type Error = StorageError;

    fn try_from(row: PushVapidMetaRow) -> Result<Self, Self::Error> {
        Ok(Self {
            public_key_b64url: row.public_key_b64url,
            subject: row.subject,
            secret_storage_kind: row.secret_storage_kind,
            created_at_ms: i64_to_u64(row.created_at_ms, "vapid.created_at_ms")?,
            rotated_at_ms: i64_to_u64(row.rotated_at_ms, "vapid.rotated_at_ms")?,
        })
    }
}

#[derive(FromRow)]
struct PushSubscriptionRow {
    subscription_id: String,
    device_id: Option<String>,
    endpoint: String,
    p256dh_b64url: String,
    auth_b64url: String,
    enabled_kinds_json: String,
    created_at_ms: i64,
    updated_at_ms: i64,
    last_success_at_ms: Option<i64>,
    last_failure_reason: Option<String>,
    consecutive_failures: i64,
}

impl TryFrom<PushSubscriptionRow> for StoredPushSubscription {
    type Error = StorageError;

    fn try_from(row: PushSubscriptionRow) -> Result<Self, Self::Error> {
        let enabled_kinds: Vec<AttentionKind> = serde_json::from_str(&row.enabled_kinds_json)?;
        let consecutive_failures = u32::try_from(row.consecutive_failures).unwrap_or(u32::MAX);
        Ok(Self {
            subscription_id: row.subscription_id,
            device_id: row.device_id,
            endpoint: row.endpoint,
            p256dh_b64url: row.p256dh_b64url,
            auth_b64url: row.auth_b64url,
            enabled_kinds,
            created_at_ms: i64_to_u64(row.created_at_ms, "push_sub.created_at_ms")?,
            updated_at_ms: i64_to_u64(row.updated_at_ms, "push_sub.updated_at_ms")?,
            last_success_at_ms: row
                .last_success_at_ms
                .map(|v| i64_to_u64(v, "push_sub.last_success_at_ms"))
                .transpose()?,
            last_failure_reason: row.last_failure_reason,
            consecutive_failures,
        })
    }
}

#[derive(FromRow)]
struct PushWebhookRow {
    webhook_id: String,
    kind: String,
    name: String,
    masked_url: String,
    secret_ref: String,
    enabled: i64,
    enabled_kinds_json: String,
    last_status_code: Option<i64>,
    last_delivery_at_ms: Option<i64>,
    last_error_redacted: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl TryFrom<PushWebhookRow> for StoredPushWebhook {
    type Error = StorageError;

    fn try_from(row: PushWebhookRow) -> Result<Self, Self::Error> {
        let kind = WebhookKind::from_db_str(&row.kind).ok_or_else(|| {
            StorageError::InvalidData(format!("unknown webhook kind: {}", row.kind))
        })?;
        let enabled_kinds: Vec<AttentionKind> = serde_json::from_str(&row.enabled_kinds_json)?;
        let last_status_code = row
            .last_status_code
            .map(|v| {
                u16::try_from(v).map_err(|_| {
                    StorageError::InvalidData(format!("invalid webhook last_status_code: {v}"))
                })
            })
            .transpose()?;
        Ok(Self {
            record: PushWebhookRecord {
                webhook_id: row.webhook_id,
                kind,
                name: row.name,
                masked_url: row.masked_url,
                enabled: row.enabled != 0,
                enabled_kinds,
                last_status_code,
                last_delivery_at_ms: row
                    .last_delivery_at_ms
                    .map(|v| i64_to_u64(v, "webhook.last_delivery_at_ms"))
                    .transpose()?,
                last_error_redacted: row.last_error_redacted,
                created_at_ms: i64_to_u64(row.created_at_ms, "webhook.created_at_ms")?,
                updated_at_ms: i64_to_u64(row.updated_at_ms, "webhook.updated_at_ms")?,
            },
            secret_ref: row.secret_ref,
        })
    }
}

#[derive(FromRow)]
struct ImportedSessionRow {
    import_id: String,
    session_id: String,
    workspace_id: String,
    source_kind: String,
    source_session_key: String,
    source_file_sha256: String,
    source_display_hint: String,
    upstream_session_id: Option<String>,
    native_resume_supported: i64,
    native_resume_driver_id: Option<String>,
    imported_turn_count: i64,
    imported_message_count: i64,
    imported_event_count: i64,
    imported_at_ms: i64,
}

impl TryFrom<ImportedSessionRow> for ImportedSessionRecord {
    type Error = StorageError;

    fn try_from(row: ImportedSessionRow) -> Result<Self, Self::Error> {
        let source_kind = ImportSourceKind::from_db_str(&row.source_kind).ok_or_else(|| {
            StorageError::InvalidData(format!("unknown import source_kind: {}", row.source_kind))
        })?;
        Ok(Self {
            import_id: row.import_id,
            session_id: row.session_id,
            workspace_id: row.workspace_id,
            source_kind,
            source_session_key: row.source_session_key,
            source_file_sha256: row.source_file_sha256,
            source_display_hint: row.source_display_hint,
            upstream_session_id: row.upstream_session_id,
            native_resume_supported: row.native_resume_supported != 0,
            native_resume_driver_id: row.native_resume_driver_id,
            imported_turn_count: u32::try_from(row.imported_turn_count).unwrap_or(u32::MAX),
            imported_message_count: u32::try_from(row.imported_message_count).unwrap_or(u32::MAX),
            imported_event_count: u32::try_from(row.imported_event_count).unwrap_or(u32::MAX),
            imported_at_ms: i64_to_u64(row.imported_at_ms, "imported_session.imported_at_ms")?,
        })
    }
}

#[derive(FromRow)]
struct SessionMessageRow {
    message_id: i64,
    session_id: String,
    turn_id: String,
    role: String,
    content: String,
    seq_id: i64,
    created_at_ms: i64,
}

impl TryFrom<SessionMessageRow> for SessionMessageEntry {
    type Error = StorageError;

    fn try_from(row: SessionMessageRow) -> Result<Self, Self::Error> {
        Ok(Self {
            message_id: row.message_id,
            session_id: row.session_id,
            turn_id: row.turn_id,
            role: row.role,
            content: row.content,
            seq_id: i64_to_u64(row.seq_id, "session_message.seq_id")?,
            created_at_ms: i64_to_u64(row.created_at_ms, "session_message.created_at_ms")?,
        })
    }
}

// =========================================================================
// SqliteStorage M5 CRUD 実装（全書込は BEGIN IMMEDIATE トランザクション）
// =========================================================================

impl SqliteStorage {
    // ---------------------------------------------------------------------
    // 1. remote_pairing_tokens
    // ---------------------------------------------------------------------

    /// ワンタイム QR ペアリングトークンを新規登録する。
    pub async fn create_pairing_token(
        &self,
        input: &NewPairingToken,
    ) -> Result<PairingTokenRecord, StorageError> {
        let created_at = u64_to_i64(input.created_at_ms, "pairing.created_at_ms")?;
        let expires_at = u64_to_i64(input.expires_at_ms, "pairing.expires_at_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO remote_pairing_tokens \
             (pairing_id, token_sha256, rp_id, rp_origin, device_label_hint, created_at_ms, expires_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(&input.pairing_id)
        .bind(&input.token_sha256)
        .bind(&input.rp_id)
        .bind(&input.rp_origin)
        .bind(&input.device_label_hint)
        .bind(created_at)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(PairingTokenRecord {
            pairing_id: input.pairing_id.clone(),
            token_sha256: input.token_sha256.clone(),
            rp_id: input.rp_id.clone(),
            rp_origin: input.rp_origin.clone(),
            device_label_hint: input.device_label_hint.clone(),
            created_at_ms: input.created_at_ms,
            expires_at_ms: input.expires_at_ms,
            redeemed_at_ms: None,
            registration_ticket_sha256: None,
            ticket_expires_at_ms: None,
            ticket_consumed_at_ms: None,
            completed_device_id: None,
        })
    }

    /// ペアリングトークンを単一 `BEGIN IMMEDIATE` Tx で原子的に単回引換し、登録チケットを発行する。
    pub async fn redeem_pairing_token_atomic(
        &self,
        token_sha256: &str,
        registration_ticket_sha256: &str,
        now_ms: u64,
        ticket_ttl_ms: u64,
    ) -> Result<Option<PairingTokenRecord>, StorageError> {
        let now = u64_to_i64(now_ms, "now_ms")?;
        let ticket_expires_ms = now_ms.saturating_add(ticket_ttl_ms);
        let ticket_expires = u64_to_i64(ticket_expires_ms, "ticket_expires_at_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<PairingTokenRow> = sqlx::query_as(
            "UPDATE remote_pairing_tokens \
             SET redeemed_at_ms = ?1, \
                 registration_ticket_sha256 = ?2, \
                 ticket_expires_at_ms = ?3 \
             WHERE token_sha256 = ?4 \
               AND redeemed_at_ms IS NULL \
               AND expires_at_ms > ?1 \
             RETURNING pairing_id, token_sha256, rp_id, rp_origin, device_label_hint, \
                       created_at_ms, expires_at_ms, redeemed_at_ms, \
                       registration_ticket_sha256, ticket_expires_at_ms, \
                       ticket_consumed_at_ms, completed_device_id",
        )
        .bind(now)
        .bind(registration_ticket_sha256)
        .bind(ticket_expires)
        .bind(token_sha256)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 引換済み登録チケット（120 秒有効・単回使用）を原子的に検証・消費する。
    pub async fn consume_registration_ticket_atomic(
        &self,
        registration_ticket_sha256: &str,
        now_ms: u64,
    ) -> Result<Option<PairingTokenRecord>, StorageError> {
        let now = u64_to_i64(now_ms, "now_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<PairingTokenRow> = sqlx::query_as(
            "UPDATE remote_pairing_tokens \
             SET ticket_consumed_at_ms = ?2 \
             WHERE registration_ticket_sha256 = ?1 \
               AND redeemed_at_ms IS NOT NULL \
               AND ticket_consumed_at_ms IS NULL \
               AND completed_device_id IS NULL \
               AND ticket_expires_at_ms > ?2 \
             RETURNING pairing_id, token_sha256, rp_id, rp_origin, device_label_hint, \
                       created_at_ms, expires_at_ms, redeemed_at_ms, \
                       registration_ticket_sha256, ticket_expires_at_ms, \
                       ticket_consumed_at_ms, completed_device_id",
        )
        .bind(registration_ticket_sha256)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;

        row.map(TryInto::try_into).transpose()
    }

    /// ペアリング完了時に紐づく端末 ID を記録する。
    pub async fn mark_pairing_completed(
        &self,
        pairing_id: &str,
        device_id: &str,
    ) -> Result<bool, StorageError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query(
            "UPDATE remote_pairing_tokens \
             SET completed_device_id = ?1 \
             WHERE pairing_id = ?2 AND completed_device_id IS NULL",
        )
        .bind(device_id)
        .bind(pairing_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    /// ペアリング完了済みレコードの `rp_origin` 一覧を重複なく返す（非 443 ポート再起動復元用）。
    pub async fn list_completed_pairing_origins(&self) -> Result<Vec<String>, StorageError> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT rp_origin \
             FROM remote_pairing_tokens \
             WHERE completed_device_id IS NOT NULL \
             ORDER BY rp_origin ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(origin,)| origin).collect())
    }

    /// 期限切れの未完了ペアリングトークンを削除する（生体認証待機中の有効な Challenge を持つ親行は保護する）。
    pub async fn prune_expired_pairing_tokens(&self, now_ms: u64) -> Result<u64, StorageError> {
        let now = u64_to_i64(now_ms, "now_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query(
            "DELETE FROM remote_pairing_tokens \
             WHERE ((redeemed_at_ms IS NULL AND expires_at_ms <= ?1) \
                    OR (completed_device_id IS NULL AND ticket_expires_at_ms IS NOT NULL AND ticket_expires_at_ms <= ?1)) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM webauthn_challenges c \
                   WHERE c.pairing_id = remote_pairing_tokens.pairing_id \
                     AND c.consumed_at_ms IS NULL \
                     AND c.expires_at_ms > ?1 \
               )",
        )
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected())
    }

    // ---------------------------------------------------------------------
    // 2. webauthn_challenges
    // ---------------------------------------------------------------------

    /// WebAuthn ワンタイム Challenge を新規登録する。
    pub async fn create_webauthn_challenge(
        &self,
        input: &NewWebAuthnChallenge,
    ) -> Result<WebAuthnChallengeRecord, StorageError> {
        let created_at = u64_to_i64(input.created_at_ms, "challenge.created_at_ms")?;
        let expires_at = u64_to_i64(input.expires_at_ms, "challenge.expires_at_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO webauthn_challenges \
             (challenge_id, ceremony_kind, challenge_b64url, rp_id, rp_origin, pairing_id, \
              user_handle, device_name, created_at_ms, expires_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .bind(&input.challenge_id)
        .bind(input.ceremony_kind.as_str())
        .bind(&input.challenge_b64url)
        .bind(&input.rp_id)
        .bind(&input.rp_origin)
        .bind(&input.pairing_id)
        .bind(&input.user_handle)
        .bind(&input.device_name)
        .bind(created_at)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(WebAuthnChallengeRecord {
            challenge_id: input.challenge_id.clone(),
            ceremony_kind: input.ceremony_kind,
            challenge_b64url: input.challenge_b64url.clone(),
            rp_id: input.rp_id.clone(),
            rp_origin: input.rp_origin.clone(),
            pairing_id: input.pairing_id.clone(),
            user_handle: input.user_handle.clone(),
            device_name: input.device_name.clone(),
            created_at_ms: input.created_at_ms,
            expires_at_ms: input.expires_at_ms,
            consumed_at_ms: None,
        })
    }

    /// WebAuthn Challenge を `challenge_b64url`・`ceremony_kind`・未消費・期限内で原子消費する。
    pub async fn consume_webauthn_challenge_atomic(
        &self,
        challenge_b64url: &str,
        ceremony_kind: WebAuthnCeremonyKind,
        now_ms: u64,
    ) -> Result<Option<WebAuthnChallengeRecord>, StorageError> {
        let now = u64_to_i64(now_ms, "now_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<WebAuthnChallengeRow> = sqlx::query_as(
            "UPDATE webauthn_challenges \
             SET consumed_at_ms = ?1 \
             WHERE challenge_b64url = ?2 \
               AND ceremony_kind = ?3 \
               AND consumed_at_ms IS NULL \
               AND expires_at_ms > ?1 \
             RETURNING challenge_id, ceremony_kind, challenge_b64url, rp_id, rp_origin, \
                       pairing_id, user_handle, device_name, created_at_ms, expires_at_ms, consumed_at_ms",
        )
        .bind(now)
        .bind(challenge_b64url)
        .bind(ceremony_kind.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 期限切れまたは消費済みの WebAuthn Challenge を削除する。
    pub async fn prune_expired_webauthn_challenges(
        &self,
        now_ms: i64,
    ) -> Result<u64, StorageError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query(
            "DELETE FROM webauthn_challenges \
             WHERE expires_at_ms <= ?1 OR consumed_at_ms IS NOT NULL",
        )
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected())
    }

    // ---------------------------------------------------------------------
    // 3. passkey_credentials
    // ---------------------------------------------------------------------

    /// 登録済み Passkey 資格情報を永続化する。
    pub async fn create_passkey_credential(
        &self,
        input: &NewPasskeyCredential,
    ) -> Result<PasskeyCredentialRecord, StorageError> {
        let sign_count = i64::from(input.sign_count);
        let transports_json = serde_json::to_string(&input.transports)?;
        let created_at = u64_to_i64(input.created_at_ms, "passkey.created_at_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO passkey_credentials \
             (device_id, credential_id, user_handle, public_key_cose, public_key_sec1, \
              sign_count, aaguid, transports_json, device_name, rp_id, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )
        .bind(&input.device_id)
        .bind(&input.credential_id)
        .bind(&input.user_handle)
        .bind(&input.public_key_cose)
        .bind(&input.public_key_sec1)
        .bind(sign_count)
        .bind(&input.aaguid)
        .bind(transports_json)
        .bind(&input.device_name)
        .bind(&input.rp_id)
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(PasskeyCredentialRecord {
            device_id: input.device_id.clone(),
            credential_id: input.credential_id.clone(),
            user_handle: input.user_handle.clone(),
            public_key_cose: input.public_key_cose.clone(),
            public_key_sec1: input.public_key_sec1.clone(),
            sign_count: input.sign_count,
            aaguid: input.aaguid.clone(),
            transports: input.transports.clone(),
            device_name: input.device_name.clone(),
            rp_id: input.rp_id.clone(),
            created_at_ms: input.created_at_ms,
            last_used_at_ms: None,
            revoked_at_ms: None,
        })
    }

    /// `credential_id` から Passkey 資格情報を取得する。
    pub async fn get_passkey_by_credential_id(
        &self,
        credential_id: &str,
    ) -> Result<Option<PasskeyCredentialRecord>, StorageError> {
        let row: Option<PasskeyCredentialRow> = sqlx::query_as(
            "SELECT device_id, credential_id, user_handle, public_key_cose, public_key_sec1, \
                    sign_count, aaguid, transports_json, device_name, rp_id, \
                    created_at_ms, last_used_at_ms, revoked_at_ms \
             FROM passkey_credentials \
             WHERE credential_id = ?1",
        )
        .bind(credential_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 有効な（未失効の）Passkey 資格情報一覧を `created_at_ms` 降順で取得する（任意で `rp_id` 絞り込み）。
    pub async fn list_active_passkey_credentials(
        &self,
        rp_id: Option<&str>,
    ) -> Result<Vec<PasskeyCredentialRecord>, StorageError> {
        let rows: Vec<PasskeyCredentialRow> = match rp_id {
            Some(rp) => sqlx::query_as(
                "SELECT device_id, credential_id, user_handle, public_key_cose, public_key_sec1, \
                            sign_count, aaguid, transports_json, device_name, rp_id, \
                            created_at_ms, last_used_at_ms, revoked_at_ms \
                     FROM passkey_credentials \
                     WHERE revoked_at_ms IS NULL AND rp_id = ?1 \
                     ORDER BY created_at_ms DESC, device_id ASC",
            )
            .bind(rp)
            .fetch_all(&self.pool)
            .await?,
            None => sqlx::query_as(
                "SELECT device_id, credential_id, user_handle, public_key_cose, public_key_sec1, \
                            sign_count, aaguid, transports_json, device_name, rp_id, \
                            created_at_ms, last_used_at_ms, revoked_at_ms \
                     FROM passkey_credentials \
                     WHERE revoked_at_ms IS NULL \
                     ORDER BY created_at_ms DESC, device_id ASC",
            )
            .fetch_all(&self.pool)
            .await?,
        };

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 登録済み Passkey 端末一覧を有効セッション数集計付きで取得する。
    pub async fn list_passkey_devices(
        &self,
        now_ms: u64,
    ) -> Result<Vec<PasskeyDeviceRecord>, StorageError> {
        let now = u64_to_i64(now_ms, "now_ms")?;
        let rows: Vec<PasskeyDeviceSummaryRow> = sqlx::query_as(
            "SELECT p.device_id, p.device_name, p.rp_id, p.aaguid, p.transports_json, \
                    p.created_at_ms, p.last_used_at_ms, p.revoked_at_ms, \
                    COALESCE(SUM(CASE WHEN p.revoked_at_ms IS NULL AND s.revoked_at_ms IS NULL AND s.expires_at_ms > ?1 THEN 1 ELSE 0 END), 0) AS active_session_count \
             FROM passkey_credentials p \
             LEFT JOIN remote_sessions s ON s.device_id = p.device_id \
             GROUP BY p.device_id \
             ORDER BY p.created_at_ms DESC, p.device_id ASC",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 有効な（未失効の）Passkey が 1 件以上登録されているかを返す。
    pub async fn has_active_passkeys(&self) -> Result<bool, StorageError> {
        let exists: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM passkey_credentials WHERE revoked_at_ms IS NULL)",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(exists != 0)
    }

    /// Passkey 認証成功時に単一 `BEGIN IMMEDIATE` Tx 内で `sign_count` の単調性を検証し更新する。
    pub async fn update_passkey_sign_count_and_last_used(
        &self,
        device_id: &str,
        new_sign_count: u32,
        last_used_at_ms: u64,
    ) -> Result<PasskeySignCountUpdate, StorageError> {
        let last_used = u64_to_i64(last_used_at_ms, "passkey.last_used_at_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let existing: Option<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT sign_count, revoked_at_ms \
             FROM passkey_credentials \
             WHERE device_id = ?1",
        )
        .bind(device_id)
        .fetch_optional(&mut *tx)
        .await?;

        let Some((stored_raw, revoked_at_ms)) = existing else {
            tx.commit().await?;
            return Ok(PasskeySignCountUpdate::NotFoundOrRevoked);
        };
        if revoked_at_ms.is_some() {
            tx.commit().await?;
            return Ok(PasskeySignCountUpdate::NotFoundOrRevoked);
        }

        let stored = u32::try_from(stored_raw).map_err(|_| {
            StorageError::InvalidData(format!("invalid passkey sign_count: {stored_raw}"))
        })?;
        if !((new_sign_count == 0 && stored == 0) || new_sign_count > stored) {
            tx.commit().await?;
            return Ok(PasskeySignCountUpdate::CloneDetected {
                stored,
                received: new_sign_count,
            });
        }

        let res = sqlx::query(
            "UPDATE passkey_credentials \
             SET sign_count = ?1, \
                 last_used_at_ms = MAX(COALESCE(last_used_at_ms, 0), ?2) \
             WHERE device_id = ?3 AND revoked_at_ms IS NULL",
        )
        .bind(i64::from(new_sign_count))
        .bind(last_used)
        .bind(device_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        if res.rows_affected() > 0 {
            Ok(PasskeySignCountUpdate::Updated)
        } else {
            Ok(PasskeySignCountUpdate::NotFoundOrRevoked)
        }
    }

    /// 端末失効・全リモートセッション無効化・紐づく Push 購読削除を単一 `BEGIN IMMEDIATE` Tx で原子実行する。
    pub async fn revoke_passkey_device_atomic(
        &self,
        device_id: &str,
        revoked_at_ms: u64,
    ) -> Result<RevokePasskeyDeviceOutcome, StorageError> {
        let revoked_at = u64_to_i64(revoked_at_ms, "revoked_at_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        let device_res = sqlx::query(
            "UPDATE passkey_credentials \
             SET revoked_at_ms = ?1 \
             WHERE device_id = ?2 AND revoked_at_ms IS NULL",
        )
        .bind(revoked_at)
        .bind(device_id)
        .execute(&mut *tx)
        .await?;

        let revoked_session_ids: Vec<String> = sqlx::query_scalar(
            "UPDATE remote_sessions \
             SET revoked_at_ms = ?1 \
             WHERE device_id = ?2 AND revoked_at_ms IS NULL \
             RETURNING remote_session_id",
        )
        .bind(revoked_at)
        .bind(device_id)
        .fetch_all(&mut *tx)
        .await?;

        let removed_subscription_ids: Vec<String> = sqlx::query_scalar(
            "DELETE FROM push_subscriptions \
             WHERE device_id = ?1 \
             RETURNING subscription_id",
        )
        .bind(device_id)
        .fetch_all(&mut *tx)
        .await?;

        tx.commit().await?;

        let removed_subscription_count =
            u32::try_from(removed_subscription_ids.len()).unwrap_or(u32::MAX);
        Ok(RevokePasskeyDeviceOutcome {
            revoked: device_res.rows_affected() > 0,
            revoked_session_ids,
            removed_subscription_ids,
            removed_subscription_count,
        })
    }

    // ---------------------------------------------------------------------
    // 4. remote_sessions
    // ---------------------------------------------------------------------

    /// リモート Cookie セッションを新規作成する。
    pub async fn create_remote_session(
        &self,
        input: &NewRemoteSession,
    ) -> Result<RemoteSessionRecord, StorageError> {
        let created_at = u64_to_i64(input.created_at_ms, "remote_session.created_at_ms")?;
        let last_seen = u64_to_i64(input.last_seen_at_ms, "remote_session.last_seen_at_ms")?;
        let expires_at = u64_to_i64(input.expires_at_ms, "remote_session.expires_at_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO remote_sessions \
             (remote_session_id, session_token_sha256, device_id, created_at_ms, last_seen_at_ms, expires_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(&input.remote_session_id)
        .bind(&input.session_token_sha256)
        .bind(&input.device_id)
        .bind(created_at)
        .bind(last_seen)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(RemoteSessionRecord {
            remote_session_id: input.remote_session_id.clone(),
            session_token_sha256: input.session_token_sha256.clone(),
            device_id: input.device_id.clone(),
            created_at_ms: input.created_at_ms,
            last_seen_at_ms: input.last_seen_at_ms,
            expires_at_ms: input.expires_at_ms,
            revoked_at_ms: None,
        })
    }

    /// リモートセッションを検証し、未失効・期限内・端末未失効すべてを満たす場合のみ `last_seen_at_ms` を更新して返す。
    pub async fn validate_and_touch_remote_session(
        &self,
        session_token_sha256: &str,
        now_ms: u64,
    ) -> Result<Option<RemoteSessionRecord>, StorageError> {
        let now = u64_to_i64(now_ms, "now_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: Option<RemoteSessionRow> = sqlx::query_as(
            "UPDATE remote_sessions \
             SET last_seen_at_ms = ?1 \
             WHERE session_token_sha256 = ?2 \
               AND revoked_at_ms IS NULL \
               AND expires_at_ms > ?1 \
               AND EXISTS ( \
                   SELECT 1 FROM passkey_credentials p \
                   WHERE p.device_id = remote_sessions.device_id \
                     AND p.revoked_at_ms IS NULL \
               ) \
             RETURNING remote_session_id, session_token_sha256, device_id, \
                       created_at_ms, last_seen_at_ms, expires_at_ms, revoked_at_ms",
        )
        .bind(now)
        .bind(session_token_sha256)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;

        row.map(TryInto::try_into).transpose()
    }

    /// セッショントークンハッシュに一致するリモートセッションを失効させ、失効した `remote_session_id` を返す。
    pub async fn revoke_remote_session_by_token_sha256(
        &self,
        session_token_sha256: &str,
        revoked_at_ms: u64,
    ) -> Result<Option<String>, StorageError> {
        let revoked_at = u64_to_i64(revoked_at_ms, "revoked_at_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let revoked_id: Option<String> = sqlx::query_scalar(
            "UPDATE remote_sessions \
             SET revoked_at_ms = ?1 \
             WHERE session_token_sha256 = ?2 AND revoked_at_ms IS NULL \
             RETURNING remote_session_id",
        )
        .bind(revoked_at)
        .bind(session_token_sha256)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(revoked_id)
    }

    // ---------------------------------------------------------------------
    // 5. push_vapid_meta
    // ---------------------------------------------------------------------

    /// 単一行の VAPID 公開メタデータを取得する。
    pub async fn get_vapid_meta(&self) -> Result<Option<PushVapidMetaRecord>, StorageError> {
        let row: Option<PushVapidMetaRow> = sqlx::query_as(
            "SELECT public_key_b64url, subject, secret_storage_kind, created_at_ms, rotated_at_ms \
             FROM push_vapid_meta WHERE singleton_id = 1",
        )
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// VAPID 公開メタデータを Upsert する。
    pub async fn upsert_vapid_meta(
        &self,
        meta: &PushVapidMetaRecord,
    ) -> Result<PushVapidMetaRecord, StorageError> {
        let created_at = u64_to_i64(meta.created_at_ms, "vapid.created_at_ms")?;
        let rotated_at = u64_to_i64(meta.rotated_at_ms, "vapid.rotated_at_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO push_vapid_meta \
             (singleton_id, public_key_b64url, subject, secret_storage_kind, created_at_ms, rotated_at_ms) \
             VALUES (1, ?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(singleton_id) DO UPDATE SET \
                 public_key_b64url = excluded.public_key_b64url, \
                 subject = excluded.subject, \
                 secret_storage_kind = excluded.secret_storage_kind, \
                 rotated_at_ms = excluded.rotated_at_ms",
        )
        .bind(&meta.public_key_b64url)
        .bind(&meta.subject)
        .bind(&meta.secret_storage_kind)
        .bind(created_at)
        .bind(rotated_at)
        .execute(&mut *tx)
        .await?;
        let row: PushVapidMetaRow = sqlx::query_as(
            "SELECT public_key_b64url, subject, secret_storage_kind, created_at_ms, rotated_at_ms \
             FROM push_vapid_meta WHERE singleton_id = 1",
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;

        row.try_into()
    }

    // ---------------------------------------------------------------------
    // 6. push_subscriptions
    // ---------------------------------------------------------------------

    /// Web Push 購読を `endpoint` 一意制約で Upsert する。
    pub async fn upsert_push_subscription(
        &self,
        input: &UpsertPushSubscription,
    ) -> Result<StoredPushSubscription, StorageError> {
        let enabled_kinds_json = serde_json::to_string(&input.enabled_kinds)?;
        let now = u64_to_i64(input.now_ms, "push_sub.now_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: PushSubscriptionRow = sqlx::query_as(
            "INSERT INTO push_subscriptions \
             (subscription_id, device_id, endpoint, p256dh_b64url, auth_b64url, \
              enabled_kinds_json, created_at_ms, updated_at_ms, consecutive_failures) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 0) \
             ON CONFLICT(endpoint) DO UPDATE SET \
                 device_id = COALESCE(excluded.device_id, push_subscriptions.device_id), \
                 p256dh_b64url = excluded.p256dh_b64url, \
                 auth_b64url = excluded.auth_b64url, \
                 enabled_kinds_json = excluded.enabled_kinds_json, \
                 updated_at_ms = excluded.updated_at_ms, \
                 last_failure_reason = NULL, \
                 consecutive_failures = 0 \
             RETURNING subscription_id, device_id, endpoint, p256dh_b64url, auth_b64url, \
                       enabled_kinds_json, created_at_ms, updated_at_ms, \
                       last_success_at_ms, last_failure_reason, consecutive_failures",
        )
        .bind(&input.subscription_id)
        .bind(&input.device_id)
        .bind(&input.endpoint)
        .bind(&input.p256dh_b64url)
        .bind(&input.auth_b64url)
        .bind(enabled_kinds_json)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;

        row.try_into()
    }

    /// `subscription_id` で Web Push 購読を 1 件取得する。
    pub async fn get_push_subscription(
        &self,
        subscription_id: &str,
    ) -> Result<Option<StoredPushSubscription>, StorageError> {
        let row: Option<PushSubscriptionRow> = sqlx::query_as(
            "SELECT subscription_id, device_id, endpoint, p256dh_b64url, auth_b64url, \
                    enabled_kinds_json, created_at_ms, updated_at_ms, \
                    last_success_at_ms, last_failure_reason, consecutive_failures \
             FROM push_subscriptions \
             WHERE subscription_id = ?1",
        )
        .bind(subscription_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 登録済み全 Web Push 購読を取得する。
    pub async fn list_push_subscriptions(
        &self,
    ) -> Result<Vec<StoredPushSubscription>, StorageError> {
        let rows: Vec<PushSubscriptionRow> = sqlx::query_as(
            "SELECT subscription_id, device_id, endpoint, p256dh_b64url, auth_b64url, \
                    enabled_kinds_json, created_at_ms, updated_at_ms, \
                    last_success_at_ms, last_failure_reason, consecutive_failures \
             FROM push_subscriptions \
             ORDER BY created_at_ms DESC, subscription_id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 指定 `AttentionKind` を購読対象に含む Web Push 購読一覧を取得する。
    pub async fn list_push_subscriptions_for_kind(
        &self,
        kind: AttentionKind,
    ) -> Result<Vec<StoredPushSubscription>, StorageError> {
        let all = self.list_push_subscriptions().await?;
        Ok(all
            .into_iter()
            .filter(|sub| sub.enabled_kinds.contains(&kind))
            .collect())
    }

    /// `subscription_id` で Web Push 購読を削除する。
    pub async fn delete_push_subscription_by_id(
        &self,
        subscription_id: &str,
    ) -> Result<bool, StorageError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query("DELETE FROM push_subscriptions WHERE subscription_id = ?1")
            .bind(subscription_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    /// `endpoint` で Web Push 購読を削除する。
    pub async fn delete_push_subscription_by_endpoint(
        &self,
        endpoint: &str,
    ) -> Result<bool, StorageError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query("DELETE FROM push_subscriptions WHERE endpoint = ?1")
            .bind(endpoint)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    /// Web Push 配信結果（成功 / 失敗理由・連続失敗数）を記録する。
    pub async fn record_push_subscription_delivery(
        &self,
        subscription_id: &str,
        success: bool,
        now_ms: u64,
        failure_reason: Option<&str>,
    ) -> Result<bool, StorageError> {
        let now = u64_to_i64(now_ms, "push_sub.delivery_at_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = if success {
            sqlx::query(
                "UPDATE push_subscriptions \
                 SET last_success_at_ms = ?1, \
                     last_failure_reason = NULL, \
                     consecutive_failures = 0, \
                     updated_at_ms = ?1 \
                 WHERE subscription_id = ?2",
            )
            .bind(now)
            .bind(subscription_id)
            .execute(&mut *tx)
            .await?
        } else {
            sqlx::query(
                "UPDATE push_subscriptions \
                 SET last_failure_reason = ?1, \
                     consecutive_failures = consecutive_failures + 1, \
                     updated_at_ms = ?2 \
                 WHERE subscription_id = ?3",
            )
            .bind(failure_reason)
            .bind(now)
            .bind(subscription_id)
            .execute(&mut *tx)
            .await?
        };
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    // ---------------------------------------------------------------------
    // 7. push_webhooks
    // ---------------------------------------------------------------------

    /// 補助 Webhook 設定を Upsert する。
    pub async fn upsert_push_webhook(
        &self,
        input: &UpsertPushWebhook,
    ) -> Result<StoredPushWebhook, StorageError> {
        let enabled_kinds_json = serde_json::to_string(&input.enabled_kinds)?;
        let now = u64_to_i64(input.now_ms, "webhook.now_ms")?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row: PushWebhookRow = sqlx::query_as(
            "INSERT INTO push_webhooks \
             (webhook_id, kind, name, masked_url, secret_ref, enabled, enabled_kinds_json, \
              created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8) \
             ON CONFLICT(webhook_id) DO UPDATE SET \
                 kind = excluded.kind, \
                 name = excluded.name, \
                 masked_url = excluded.masked_url, \
                 secret_ref = excluded.secret_ref, \
                 enabled = excluded.enabled, \
                 enabled_kinds_json = excluded.enabled_kinds_json, \
                 updated_at_ms = excluded.updated_at_ms \
             RETURNING webhook_id, kind, name, masked_url, secret_ref, enabled, enabled_kinds_json, \
                       last_status_code, last_delivery_at_ms, last_error_redacted, \
                       created_at_ms, updated_at_ms",
        )
        .bind(&input.webhook_id)
        .bind(input.kind.as_str())
        .bind(&input.name)
        .bind(&input.masked_url)
        .bind(&input.secret_ref)
        .bind(i64::from(input.enabled))
        .bind(enabled_kinds_json)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;

        row.try_into()
    }

    /// `webhook_id` で補助 Webhook 設定を取得する。
    pub async fn get_push_webhook(
        &self,
        webhook_id: &str,
    ) -> Result<Option<StoredPushWebhook>, StorageError> {
        let row: Option<PushWebhookRow> = sqlx::query_as(
            "SELECT webhook_id, kind, name, masked_url, secret_ref, enabled, enabled_kinds_json, \
                    last_status_code, last_delivery_at_ms, last_error_redacted, \
                    created_at_ms, updated_at_ms \
             FROM push_webhooks WHERE webhook_id = ?1",
        )
        .bind(webhook_id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// 登録済み全補助 Webhook 設定一覧を取得する。
    pub async fn list_push_webhooks(&self) -> Result<Vec<StoredPushWebhook>, StorageError> {
        let rows: Vec<PushWebhookRow> = sqlx::query_as(
            "SELECT webhook_id, kind, name, masked_url, secret_ref, enabled, enabled_kinds_json, \
                    last_status_code, last_delivery_at_ms, last_error_redacted, \
                    created_at_ms, updated_at_ms \
             FROM push_webhooks \
             ORDER BY created_at_ms DESC, webhook_id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 補助 Webhook 設定を削除し、削除された場合は関連する `secret_ref` を返す。
    pub async fn delete_push_webhook(
        &self,
        webhook_id: &str,
    ) -> Result<Option<String>, StorageError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let secret_ref: Option<String> = sqlx::query_scalar(
            "DELETE FROM push_webhooks WHERE webhook_id = ?1 RETURNING secret_ref",
        )
        .bind(webhook_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(secret_ref)
    }

    /// 補助 Webhook の配信結果を記録する。
    pub async fn record_push_webhook_delivery(
        &self,
        webhook_id: &str,
        status_code: Option<u16>,
        delivery_at_ms: u64,
        error_redacted: Option<&str>,
    ) -> Result<bool, StorageError> {
        let delivery_at = u64_to_i64(delivery_at_ms, "webhook.delivery_at_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query(
            "UPDATE push_webhooks \
             SET last_status_code = ?1, \
                 last_delivery_at_ms = ?2, \
                 last_error_redacted = ?3, \
                 updated_at_ms = ?2 \
             WHERE webhook_id = ?4",
        )
        .bind(status_code.map(i64::from))
        .bind(delivery_at)
        .bind(error_redacted)
        .bind(webhook_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    // ---------------------------------------------------------------------
    // 8. imported_sessions & session_messages 末尾取得
    // ---------------------------------------------------------------------

    /// `(workspace_id, source_session_key)` で既インポート済み履歴を検索する。
    pub async fn find_imported_session_by_key(
        &self,
        workspace_id: &str,
        source_session_key: &str,
    ) -> Result<Option<ImportedSessionRecord>, StorageError> {
        let row: Option<ImportedSessionRow> = sqlx::query_as(
            "SELECT import_id, session_id, workspace_id, source_kind, source_session_key, \
                    source_file_sha256, source_display_hint, upstream_session_id, \
                    native_resume_supported, native_resume_driver_id, \
                    imported_turn_count, imported_message_count, imported_event_count, imported_at_ms \
             FROM imported_sessions \
             WHERE workspace_id = ?1 AND source_session_key = ?2",
        )
        .bind(workspace_id)
        .bind(source_session_key)
        .fetch_optional(&self.pool)
        .await?;

        row.map(TryInto::try_into).transpose()
    }

    /// インポート済みセッション履歴一覧を `imported_at_ms` 降順で取得する。
    pub async fn list_imported_sessions(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<ImportedSessionRecord>, StorageError> {
        let rows: Vec<ImportedSessionRow> = match workspace_id {
            Some(ws_id) => {
                sqlx::query_as(
                    "SELECT import_id, session_id, workspace_id, source_kind, source_session_key, \
                            source_file_sha256, source_display_hint, upstream_session_id, \
                            native_resume_supported, native_resume_driver_id, \
                            imported_turn_count, imported_message_count, imported_event_count, imported_at_ms \
                     FROM imported_sessions \
                     WHERE workspace_id = ?1 \
                     ORDER BY imported_at_ms DESC, import_id ASC",
                )
                .bind(ws_id)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as(
                    "SELECT import_id, session_id, workspace_id, source_kind, source_session_key, \
                            source_file_sha256, source_display_hint, upstream_session_id, \
                            native_resume_supported, native_resume_driver_id, \
                            imported_turn_count, imported_message_count, imported_event_count, imported_at_ms \
                     FROM imported_sessions \
                     ORDER BY imported_at_ms DESC, import_id ASC",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// 単一 `BEGIN IMMEDIATE` Tx 内で `sessions` + `session_events` + `session_messages` (FTS5 連動) + `imported_sessions` を原子投入する。
    pub async fn import_session_atomic(
        &self,
        input: &ImportSessionAtomicInput,
    ) -> Result<(ImportedSessionRecord, SessionSummary), StorageError> {
        let session = &input.session;
        let rec = &input.import_record;
        if rec.session_id != session.session_id || rec.workspace_id != session.workspace_id {
            return Err(StorageError::InvalidData(
                "import_record session_id/workspace_id must match session".to_owned(),
            ));
        }
        for ev in &input.events {
            if ev.seq_id == 0 {
                return Err(StorageError::InvalidData(
                    "import event seq_id must be greater than 0".to_owned(),
                ));
            }
            if ev.session_id != session.session_id {
                return Err(StorageError::InvalidData(format!(
                    "import event session_id ({}) must match session ({})",
                    ev.session_id, session.session_id
                )));
            }
        }

        let status = session_status_to_str(session.status);
        let target_json = serde_json::to_string(&session.target)?;
        let validated_reasoning_effort =
            crate::validate_reasoning_effort(session.reasoning_effort.as_deref())?;
        let session_created = u64_to_i64(session.created_at_ms, "session.created_at_ms")?;
        let session_updated = u64_to_i64(session.updated_at_ms, "session.updated_at_ms")?;
        let imported_at = u64_to_i64(rec.imported_at_ms, "imported_session.imported_at_ms")?;
        let self_handover_upto_seq = input
            .self_handover_upto_seq_id
            .map(|v| u64_to_i64(v, "session.self_handover_upto_seq_id"))
            .transpose()?;

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

        sqlx::query(
            "INSERT INTO sessions \
             (session_id, workspace_id, driver_id, external_session_id, parent_session_id, title, \
              status, target_json, worktree_path, model_override, reasoning_effort, harness_name, \
              harness_role, workflow_run_id, workflow_stage_id, last_error, \
              self_handover_upto_seq_id, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        )
        .bind(&session.session_id)
        .bind(&session.workspace_id)
        .bind(&session.driver_id)
        .bind(&session.external_session_id)
        .bind(&session.parent_session_id)
        .bind(&session.title)
        .bind(status)
        .bind(target_json)
        .bind(&session.worktree_path)
        .bind(&session.model_override)
        .bind(&validated_reasoning_effort)
        .bind(&session.harness_name)
        .bind(&session.harness_role)
        .bind(&session.workflow_run_id)
        .bind(&session.workflow_stage_id)
        .bind(&session.last_error)
        .bind(self_handover_upto_seq)
        .bind(session_created)
        .bind(session_updated)
        .execute(&mut *tx)
        .await?;

        for ev in &input.events {
            let seq = u64_to_i64(ev.seq_id, "import.event.seq_id")?;
            let created = u64_to_i64(ev.created_at_ms, "import.event.created_at_ms")?;
            let event_kind = ev.event.kind_name();
            let turn_id = ev.turn_id.as_deref().or_else(|| ev.event.turn_id());
            let event_json = serde_json::to_string(&ev.event)?;

            sqlx::query(
                "INSERT INTO session_events \
                 (seq_id, session_id, turn_id, event_kind, event_json, created_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(seq)
            .bind(&session.session_id)
            .bind(turn_id)
            .bind(event_kind)
            .bind(event_json)
            .bind(created)
            .execute(&mut *tx)
            .await?;
        }

        for msg in &input.messages {
            let seq = u64_to_i64(msg.seq_id, "import.message.seq_id")?;
            let created = u64_to_i64(msg.created_at_ms, "import.message.created_at_ms")?;

            sqlx::query(
                "INSERT INTO session_messages \
                 (session_id, turn_id, role, content, seq_id, created_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(&session.session_id)
            .bind(&msg.turn_id)
            .bind(&msg.role)
            .bind(&msg.content)
            .bind(seq)
            .bind(created)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(
            "INSERT INTO imported_sessions \
             (import_id, session_id, workspace_id, source_kind, source_session_key, \
              source_file_sha256, source_display_hint, upstream_session_id, \
              native_resume_supported, native_resume_driver_id, \
              continuation_mode, source_provider_hint, \
              imported_turn_count, imported_message_count, imported_event_count, imported_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        )
        .bind(&rec.import_id)
        .bind(&rec.session_id)
        .bind(&rec.workspace_id)
        .bind(rec.source_kind.as_str())
        .bind(&rec.source_session_key)
        .bind(&rec.source_file_sha256)
        .bind(&rec.source_display_hint)
        .bind(&rec.upstream_session_id)
        .bind(i64::from(rec.native_resume_supported))
        .bind(&rec.native_resume_driver_id)
        .bind(input.continuation_mode.as_str())
        .bind(&input.source_provider_hint)
        .bind(i64::from(rec.imported_turn_count))
        .bind(i64::from(rec.imported_message_count))
        .bind(i64::from(rec.imported_event_count))
        .bind(imported_at)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        let mut persisted_session = session.clone();
        persisted_session.reasoning_effort = validated_reasoning_effort;
        Ok((rec.clone(), persisted_session))
    }

    /// セッションの自己引継ぎ待機カーソル（`self_handover_upto_seq_id`）を取得する。
    pub async fn get_session_self_handover_upto_seq(
        &self,
        session_id: &str,
    ) -> Result<Option<u64>, StorageError> {
        let row: Option<(Option<i64>,)> =
            sqlx::query_as("SELECT self_handover_upto_seq_id FROM sessions WHERE session_id = ?1")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await?;

        match row.and_then(|(v,)| v) {
            Some(seq) => Ok(Some(i64_to_u64(seq, "session.self_handover_upto_seq_id")?)),
            None => Ok(None),
        }
    }

    /// 初回ターン送信成功後に `self_handover_upto_seq_id` を `NULL` へクリアする。
    pub async fn clear_session_self_handover(
        &self,
        session_id: &str,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let updated_at = u64_to_i64(updated_at_ms, "session.updated_at_ms")?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let res = sqlx::query(
            "UPDATE sessions \
             SET self_handover_upto_seq_id = NULL, \
                 updated_at_ms = ?1 \
             WHERE session_id = ?2 \
               AND self_handover_upto_seq_id IS NOT NULL",
        )
        .bind(updated_at)
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    /// 親セッションの `session_messages` 末尾から最大 `max_bytes` 以内で時系列昇順メッセージ列を取得する。
    ///
    /// `session.fork` の親会話 32 KiB 引き継ぎコンテキスト構築用。
    /// ストリーム読取でバイト上限到達時に早期打ち切りする。
    pub async fn list_session_messages_tail(
        &self,
        session_id: &str,
        max_bytes: usize,
    ) -> Result<Vec<SessionMessageEntry>, StorageError> {
        if max_bytes == 0 {
            return Ok(Vec::new());
        }

        let stream = sqlx::query_as::<_, SessionMessageRow>(
            "SELECT message_id, session_id, turn_id, role, content, seq_id, created_at_ms \
             FROM session_messages \
             WHERE session_id = ?1 \
             ORDER BY seq_id DESC, message_id DESC",
        )
        .bind(session_id)
        .fetch(&self.pool);

        collect_session_messages_tail(stream, max_bytes).await
    }

    /// 指定 `max_seq_id` 以下の `session_messages` 末尾から最大 `max_bytes` 以内で時系列昇順メッセージ列を取得する。
    ///
    /// Direct Self-Handover の初回ターン前置注入コンテキスト構築用。
    pub async fn list_session_messages_tail_up_to_seq(
        &self,
        session_id: &str,
        max_seq_id: u64,
        max_bytes: usize,
    ) -> Result<Vec<SessionMessageEntry>, StorageError> {
        if max_bytes == 0 {
            return Ok(Vec::new());
        }

        let max_seq = u64_to_i64(max_seq_id, "session_message.max_seq_id")?;
        let stream = sqlx::query_as::<_, SessionMessageRow>(
            "SELECT message_id, session_id, turn_id, role, content, seq_id, created_at_ms \
             FROM session_messages \
             WHERE session_id = ?1 AND seq_id <= ?2 \
             ORDER BY seq_id DESC, message_id DESC",
        )
        .bind(session_id)
        .bind(max_seq)
        .fetch(&self.pool);

        collect_session_messages_tail(stream, max_bytes).await
    }
}

async fn collect_session_messages_tail<'a, S>(
    mut stream: S,
    max_bytes: usize,
) -> Result<Vec<SessionMessageEntry>, StorageError>
where
    S: futures_util::Stream<Item = Result<SessionMessageRow, sqlx::Error>> + Unpin + 'a,
{
    let mut selected = Vec::new();
    let mut used_bytes: usize = 0;

    while let Some(row) = stream.try_next().await? {
        let entry: SessionMessageEntry = row.try_into()?;
        let entry_bytes = entry.role.len() + entry.content.len();
        if used_bytes + entry_bytes > max_bytes {
            if selected.is_empty() {
                // 末尾 1 件自体が max_bytes を超える場合は UTF-8 文字境界で安全に末尾切り詰めして 1 件は含める
                let budget = max_bytes.saturating_sub(entry.role.len());
                let truncated = truncate_utf8_tail(&entry.content, budget);
                selected.push(SessionMessageEntry {
                    content: truncated,
                    ..entry
                });
            }
            break;
        }
        used_bytes += entry_bytes;
        selected.push(entry);
    }

    selected.reverse();
    Ok(selected)
}

fn truncate_utf8_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}
