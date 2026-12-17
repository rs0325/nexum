//! M5 共有契約: スマホ遠隔 PWA・QR ペアリング・WebAuthn Passkey・VAPID Web Push・セッション移植。

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::{AttentionKind, SessionSummary, WorkspaceRecord};

/// M5 で追加された JSON-RPC 2.0 メソッド名定数。
pub mod rpc_methods {
    pub const REMOTE_ACCESS_STATUS: &str = "remote_access.status";
    pub const REMOTE_ACCESS_PAIRING_START: &str = "remote_access.pairing.start";
    pub const REMOTE_ACCESS_DEVICE_LIST: &str = "remote_access.device.list";
    pub const REMOTE_ACCESS_DEVICE_REVOKE: &str = "remote_access.device.revoke";
    pub const PUSH_VAPID_PUBLIC_KEY: &str = "push.vapid.public_key";
    pub const PUSH_SUBSCRIBE: &str = "push.subscribe";
    pub const PUSH_UNSUBSCRIBE: &str = "push.unsubscribe";
    pub const PUSH_SUBSCRIPTION_LIST: &str = "push.subscription.list";
    pub const PUSH_TEST: &str = "push.test";
    pub const PUSH_WEBHOOK_LIST: &str = "push.webhook.list";
    pub const PUSH_WEBHOOK_UPSERT: &str = "push.webhook.upsert";
    pub const PUSH_WEBHOOK_DELETE: &str = "push.webhook.delete";
    pub const IMPORT_DISCOVER: &str = "import.discover";
    pub const IMPORT_PREVIEW: &str = "import.preview";
    pub const IMPORT_EXECUTE: &str = "import.execute";
    pub const SESSION_FORK: &str = "session.fork";
}

/// 現在のリクエストが通過した認証モード。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAuthMode {
    /// ローカルループバック専用 `daemon.token` 認証。
    LoopbackToken,
    /// リモート Passkey (`__Host-nexum_session` Cookie) 認証。
    RemotePasskey,
    /// 未認証。
    Unauthenticated,
}

/// 登録済み Passkey 端末レコード（公開メタデータのみ）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PasskeyDeviceRecord {
    pub device_id: String,
    pub device_name: String,
    pub rp_id: String,
    pub aaguid: String,
    #[serde(default)]
    pub transports: Vec<String>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub last_used_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub revoked_at_ms: Option<u64>,
    pub active_session_count: u32,
}

/// `remote_access.status` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteAccessStatusResult {
    pub auth_mode: RemoteAuthMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub current_device_id: Option<String>,
    pub active_device_count: u32,
    pub recommended_tailscale_command: String,
    pub detected_rp_origins: Vec<String>,
}

/// `remote_access.pairing.start` RPC パラメータ型（Loopback 専用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemotePairingStartParams {
    pub rp_origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub device_label_hint: Option<String>,
}

/// `remote_access.pairing.start` RPC 結果型（`pairing_url` / `qr_svg` は `Debug` でマスク）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemotePairingStartResult {
    pub pairing_id: String,
    pub pairing_url: String,
    pub qr_svg: String,
    #[ts(type = "number")]
    pub expires_at_ms: u64,
    pub ttl_secs: u32,
}

impl fmt::Debug for RemotePairingStartResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemotePairingStartResult")
            .field("pairing_id", &self.pairing_id)
            .field("pairing_url", &"[redacted]")
            .field("qr_svg", &"[redacted]")
            .field("expires_at_ms", &self.expires_at_ms)
            .field("ttl_secs", &self.ttl_secs)
            .finish()
    }
}

/// `remote_access.device.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteDeviceListResult {
    pub devices: Vec<PasskeyDeviceRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub current_device_id: Option<String>,
}

/// `remote_access.device.revoke` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteDeviceRevokeParams {
    pub device_id: String,
}

/// `remote_access.device.revoke` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteDeviceRevokeResult {
    pub revoked: bool,
    pub disconnected_sessions: u32,
}

/// `push.vapid.public_key` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushVapidPublicKeyResult {
    pub public_key_b64url: String,
}

/// `push.subscribe` RPC パラメータ型（`endpoint` / `auth_b64url` は `Debug` でマスク）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushSubscribeParams {
    pub endpoint: String,
    pub p256dh_b64url: String,
    pub auth_b64url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub enabled_kinds: Option<Vec<AttentionKind>>,
}

impl fmt::Debug for PushSubscribeParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushSubscribeParams")
            .field("endpoint", &"[redacted]")
            .field("p256dh_b64url", &self.p256dh_b64url)
            .field("auth_b64url", &"[redacted]")
            .field("enabled_kinds", &self.enabled_kinds)
            .finish()
    }
}

/// Web Push 購読レコード（エンドポイントはマスク済み）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushSubscriptionRecord {
    pub subscription_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub device_id: Option<String>,
    pub endpoint_masked: String,
    pub enabled_kinds: Vec<AttentionKind>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub last_success_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_failure_reason: Option<String>,
    pub consecutive_failures: u32,
}

/// Web Push 購読サマリー（一覧・イベント配信用、エンドポイントはマスク済み）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushSubscriptionSummary {
    pub subscription_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub device_id: Option<String>,
    pub endpoint_masked: String,
    pub enabled_kinds: Vec<AttentionKind>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub last_success_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_failure_reason: Option<String>,
    pub consecutive_failures: u32,
}

impl From<PushSubscriptionRecord> for PushSubscriptionSummary {
    fn from(value: PushSubscriptionRecord) -> Self {
        Self {
            subscription_id: value.subscription_id,
            device_id: value.device_id,
            endpoint_masked: value.endpoint_masked,
            enabled_kinds: value.enabled_kinds,
            created_at_ms: value.created_at_ms,
            updated_at_ms: value.updated_at_ms,
            last_success_at_ms: value.last_success_at_ms,
            last_failure_reason: value.last_failure_reason,
            consecutive_failures: value.consecutive_failures,
        }
    }
}

/// `push.unsubscribe` RPC パラメータ型（`endpoint` は `Debug` でマスク）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushUnsubscribeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub subscription_id: Option<String>,
}

impl fmt::Debug for PushUnsubscribeParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushUnsubscribeParams")
            .field("endpoint", &self.endpoint.as_ref().map(|_| "[redacted]"))
            .field("subscription_id", &self.subscription_id)
            .finish()
    }
}

/// `push.unsubscribe` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushUnsubscribeResult {
    pub removed: bool,
}

/// `push.subscription.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushSubscriptionListResult {
    pub subscriptions: Vec<PushSubscriptionSummary>,
}

/// `push.test` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushTestParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub subscription_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub webhook_id: Option<String>,
}

/// `push.test` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushTestResult {
    pub delivered: u32,
    pub removed_gone: u32,
    pub failures: Vec<String>,
}

/// 補助 Webhook 種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WebhookKind {
    Discord,
    Slack,
    Ntfy,
}

impl WebhookKind {
    /// SQLite 保存用の安定文字列識別子。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Discord => "discord",
            Self::Slack => "slack",
            Self::Ntfy => "ntfy",
        }
    }

    /// 文字列識別子から `WebhookKind` を復元する。
    pub fn from_db_str(raw: &str) -> Option<Self> {
        match raw {
            "discord" => Some(Self::Discord),
            "slack" => Some(Self::Slack),
            "ntfy" => Some(Self::Ntfy),
            _ => None,
        }
    }
}

/// 補助 Webhook 設定レコード（生 URL / トークンを含まずマスク済み URL のみ保持）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushWebhookRecord {
    pub webhook_id: String,
    pub kind: WebhookKind,
    pub name: String,
    pub masked_url: String,
    pub enabled: bool,
    pub enabled_kinds: Vec<AttentionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub last_delivery_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_error_redacted: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// `push.webhook.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushWebhookListResult {
    pub webhooks: Vec<PushWebhookRecord>,
}

/// `push.webhook.upsert` RPC パラメータ型（秘密フィールドは `Debug` 出力時に必ずマスクする）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushWebhookUpsertParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub webhook_id: Option<String>,
    pub kind: WebhookKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub bearer_token: Option<String>,
    pub enabled: bool,
    pub enabled_kinds: Vec<AttentionKind>,
}

impl fmt::Debug for PushWebhookUpsertParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushWebhookUpsertParams")
            .field("webhook_id", &self.webhook_id)
            .field("kind", &self.kind)
            .field("name", &self.name)
            .field("url", &self.url.as_ref().map(|_| "[redacted]"))
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[redacted]"),
            )
            .field("enabled", &self.enabled)
            .field("enabled_kinds", &self.enabled_kinds)
            .finish()
    }
}

/// `push.webhook.delete` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushWebhookDeleteParams {
    pub webhook_id: String,
}

/// `push.webhook.delete` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PushWebhookDeleteResult {
    pub deleted: bool,
}

/// セッションインポート対応ソース種別（全 12 ツール）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ImportSourceKind {
    T3Code,
    Antigravity,
    ClaudeCode,
    Codex,
    GeminiCli,
    Opencode,
    Cursor,
    GithubCopilot,
    Cline,
    RooCode,
    ContinueDev,
    Aider,
}

impl ImportSourceKind {
    /// SQLite 保存・キー接頭辞用の安定文字列識別子。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::T3Code => "t3_code",
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::GeminiCli => "gemini_cli",
            Self::Opencode => "opencode",
            Self::Cursor => "cursor",
            Self::GithubCopilot => "github_copilot",
            Self::Cline => "cline",
            Self::RooCode => "roo_code",
            Self::ContinueDev => "continue_dev",
            Self::Aider => "aider",
        }
    }

    /// 文字列識別子から `ImportSourceKind` を復元する。
    pub fn from_db_str(raw: &str) -> Option<Self> {
        match raw {
            "t3_code" => Some(Self::T3Code),
            "antigravity" => Some(Self::Antigravity),
            "claude_code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "gemini_cli" => Some(Self::GeminiCli),
            "opencode" => Some(Self::Opencode),
            "cursor" => Some(Self::Cursor),
            "github_copilot" => Some(Self::GithubCopilot),
            "cline" => Some(Self::Cline),
            "roo_code" => Some(Self::RooCode),
            "continue_dev" => Some(Self::ContinueDev),
            "aider" => Some(Self::Aider),
            _ => None,
        }
    }
}

/// インポート後のセッション継続方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ImportContinuationMode {
    /// 元ツールの外部セッション ID と対応ネイティブドライバー（ACP / Claude CLI）で直接再開する。
    NativeResume,
    /// 利用可能なローカル実行ドライバーへ自動割当し、初回ターン送信時に直近最大 32 KiB の履歴を自己前置注入する。
    DirectHandover,
    /// 利用可能な実行ドライバーが 0 件のため、閲覧・全文検索専用のアーカイブ（`import:<kind>`）として保持する。
    ReadOnlyArchive,
}

impl ImportContinuationMode {
    /// SQLite 保存用の安定文字列識別子。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NativeResume => "native_resume",
            Self::DirectHandover => "direct_handover",
            Self::ReadOnlyArchive => "read_only_archive",
        }
    }

    /// 文字列識別子から `ImportContinuationMode` を復元する。
    pub fn from_db_str(raw: &str) -> Option<Self> {
        match raw {
            "native_resume" => Some(Self::NativeResume),
            "direct_handover" => Some(Self::DirectHandover),
            "read_only_archive" => Some(Self::ReadOnlyArchive),
            _ => None,
        }
    }
}

/// `import.discover` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImportDiscoverParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_kinds: Option<Vec<ImportSourceKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub custom_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
}

/// 発見されたインポート候補サマリー。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImportCandidateSummary {
    pub source_kind: ImportSourceKind,
    pub source_path: String,
    pub source_display_hint: String,
    pub source_session_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cwd_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub worktree_path_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_provider_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resolved_workspace_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub matched_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub matched_workspace_name: Option<String>,
    #[serde(default)]
    pub workspace_will_be_created: bool,
    #[ts(type = "number")]
    pub file_size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub modified_at_ms: Option<u64>,
    pub already_imported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub existing_session_id: Option<String>,
    pub native_resume_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub native_resume_driver_id: Option<String>,
}

/// `import.discover` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImportDiscoverResult {
    pub candidates: Vec<ImportCandidateSummary>,
}

/// `import.preview` RPC パラメータ型（マルチセッション DB / 複数会話履歴ファイル識別用の `source_session_key` 対応）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImportPreviewParams {
    pub source_kind: ImportSourceKind,
    pub source_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_session_key: Option<String>,
}

/// インポートプレビュー用の単一メッセージ抜粋。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImportMessagePreview {
    pub role: String,
    pub excerpt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub timestamp_ms: Option<u64>,
}

/// `import.preview` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImportPreviewResult {
    pub source_kind: ImportSourceKind,
    pub source_path: String,
    pub source_session_key: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cwd_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub worktree_path_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_provider_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resolved_workspace_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub matched_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub matched_workspace_name: Option<String>,
    #[serde(default)]
    pub workspace_will_be_created: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub upstream_session_id: Option<String>,
    pub turn_count: u32,
    pub message_count: u32,
    pub event_count: u32,
    pub skipped_lines: u32,
    pub native_resume_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub native_resume_driver_id: Option<String>,
    pub first_messages: Vec<ImportMessagePreview>,
    pub last_messages: Vec<ImportMessagePreview>,
}

/// `import.execute` RPC パラメータ型。
///
/// - `workspace_id` 省略時は `workspace_root_override` または会話の `cwd_hint` から自動解決・自動作成する。
/// - `auto_create_workspace` 省略時の既定値は `true`。
/// - `bind_native_resume` 省略時の既定値は `true`（旧クライアントが明示 `false` を渡した場合のみ抑止）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImportExecuteParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    pub source_kind: ImportSourceKind,
    pub source_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_session_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub auto_create_workspace: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_root_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub bind_native_resume: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title_override: Option<String>,
}

/// インポート済みセッション履歴レコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImportedSessionRecord {
    pub import_id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub source_kind: ImportSourceKind,
    pub source_session_key: String,
    pub source_file_sha256: String,
    pub source_display_hint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub upstream_session_id: Option<String>,
    pub native_resume_supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub native_resume_driver_id: Option<String>,
    pub imported_turn_count: u32,
    pub imported_message_count: u32,
    pub imported_event_count: u32,
    #[ts(type = "number")]
    pub imported_at_ms: u64,
}

/// `import.execute` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ImportExecuteResult {
    pub import_record: ImportedSessionRecord,
    pub session: SessionSummary,
    pub workspace: WorkspaceRecord,
    pub workspace_created: bool,
    pub continuation_mode: ImportContinuationMode,
}

/// `session.fork` RPC パラメータ型（別エージェントドライバーへの会話フォーク継続）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionForkParams {
    pub source_session_id: String,
    pub target_driver_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub use_native_fork_if_supported: Option<bool>,
}

// =========================================================================
// REST 認証セレモニー用リクエスト / レスポンス型
// =========================================================================

/// `GET /api/auth/status` 応答型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteAuthStatusResponse {
    pub authenticated: bool,
    pub auth_mode: RemoteAuthMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub device_id: Option<String>,
    pub has_registered_passkeys: bool,
}

/// `POST /api/auth/pairing/redeem` リクエスト型（`token` は `Debug` でマスク）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PairingRedeemRequest {
    pub token: String,
}

impl fmt::Debug for PairingRedeemRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingRedeemRequest")
            .field("token", &"[redacted]")
            .finish()
    }
}

/// `POST /api/auth/pairing/redeem` 応答型（`registration_ticket` は `Debug` でマスク）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PairingRedeemResponse {
    pub pairing_id: String,
    pub registration_ticket: String,
    #[ts(type = "number")]
    pub ticket_expires_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub device_label_hint: Option<String>,
}

impl fmt::Debug for PairingRedeemResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingRedeemResponse")
            .field("pairing_id", &self.pairing_id)
            .field("registration_ticket", &"[redacted]")
            .field("ticket_expires_at_ms", &self.ticket_expires_at_ms)
            .field("device_label_hint", &self.device_label_hint)
            .finish()
    }
}

/// `POST /api/auth/webauthn/register/start` リクエスト型。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WebAuthnRegisterStartRequest {
    pub registration_ticket: String,
    pub device_name: String,
}

impl fmt::Debug for WebAuthnRegisterStartRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebAuthnRegisterStartRequest")
            .field("registration_ticket", &"[redacted]")
            .field("device_name", &self.device_name)
            .finish()
    }
}

/// `POST /api/auth/webauthn/register/start` 応答型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct WebAuthnRegisterStartResponse {
    pub challenge_id: String,
    #[ts(type = "JsonValue")]
    pub public_key: Value,
}

/// `POST /api/auth/webauthn/register/finish` リクエスト型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct WebAuthnRegisterFinishRequest {
    pub challenge_id: String,
    pub device_name: String,
    #[ts(type = "JsonValue")]
    pub credential: Value,
}

/// `POST /api/auth/webauthn/register/finish` 応答型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WebAuthnRegisterFinishResponse {
    pub authenticated: bool,
    pub device: PasskeyDeviceRecord,
}

/// `POST /api/auth/webauthn/login/start` 応答型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct WebAuthnLoginStartResponse {
    pub challenge_id: String,
    #[ts(type = "JsonValue")]
    pub public_key: Value,
}

/// `POST /api/auth/webauthn/login/finish` リクエスト型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct WebAuthnLoginFinishRequest {
    pub challenge_id: String,
    #[ts(type = "JsonValue")]
    pub credential: Value,
}

/// `POST /api/auth/webauthn/login/finish` 応答型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WebAuthnLoginFinishResponse {
    pub authenticated: bool,
    pub device_id: String,
}

/// `POST /api/auth/logout` 応答型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteAuthLogoutResponse {
    pub logged_out: bool,
}
