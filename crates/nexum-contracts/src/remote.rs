//! M4 リモート接続・排他 Lease・SFTP・監査ログ・対象 DB Inspector 共有契約。

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::{AuthLayer, LeaseToken};

/// M4 新規 JSON-RPC メソッド定数（`remote.*` / `lease.*` / `sftp.*` / `db.*`）。
pub mod rpc_methods {
    pub const REMOTE_PRESET_LIST: &str = "remote.preset.list";
    pub const REMOTE_TARGET_LIST: &str = "remote.target.list";
    pub const REMOTE_TARGET_CREATE: &str = "remote.target.create";
    pub const REMOTE_TARGET_UPDATE: &str = "remote.target.update";
    pub const REMOTE_TARGET_DELETE: &str = "remote.target.delete";
    pub const REMOTE_TARGET_TEST: &str = "remote.target.test";
    pub const REMOTE_EXEC: &str = "remote.exec";
    pub const REMOTE_AUDIT_LIST: &str = "remote.audit.list";

    pub const LEASE_ACQUIRE: &str = "lease.acquire";
    pub const LEASE_HEARTBEAT: &str = "lease.heartbeat";
    pub const LEASE_RELEASE: &str = "lease.release";
    pub const LEASE_REVOKE: &str = "lease.revoke";
    pub const LEASE_LIST: &str = "lease.list";
    pub const LEASE_QUEUE: &str = "lease.queue";

    pub const SFTP_LIST_DIR: &str = "sftp.list_dir";
    pub const SFTP_STAT: &str = "sftp.stat";
    pub const SFTP_READ_FILE: &str = "sftp.read_file";
    pub const SFTP_WRITE_FILE: &str = "sftp.write_file";
    pub const SFTP_MKDIR: &str = "sftp.mkdir";
    pub const SFTP_REMOVE: &str = "sftp.remove";
    pub const SFTP_RENAME: &str = "sftp.rename";

    pub const DB_PROFILE_LIST: &str = "db.profile.list";
    pub const DB_PROFILE_CREATE: &str = "db.profile.create";
    pub const DB_PROFILE_DELETE: &str = "db.profile.delete";
    pub const DB_INSPECT_SCHEMA: &str = "db.inspect_schema";
    pub const DB_CLASSIFY_SQL: &str = "db.classify_sql";
    pub const DB_QUERY: &str = "db.query";
}

fn default_ssh_port() -> u16 {
    22
}

fn default_lease_ttl_ms() -> u64 {
    1_800_000
}

fn default_lease_grace_period_ms() -> u64 {
    30_000
}

// ---------------------------------------------------------------------------
// Lease ドメイン型
// ---------------------------------------------------------------------------

/// 排他リースのリソース識別子。既定 `scope = "*"` は該当 OS ユーザー全体を排他ロックする。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
pub struct LeaseKey {
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
}

/// リース状態遷移（`Queued -> Active <-> GracePeriod -> Expired | Released | Revoked`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum LeaseState {
    Queued,
    Active,
    GracePeriod,
    Expired,
    Released,
    Revoked,
}

/// 競合発生時の振る舞いポリシー。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum LeaseConflictPolicy {
    /// 自動で FIFO 待機キューへ入る（Canvas 上で `LeaseWait` 紫表示）。
    #[default]
    AutoQueue,
    /// FIFO キューへ仮登録しつつ Attention Inbox に `LeaseConflict` 判断カードを起票する。
    AskAttention,
    /// 待機せず即座に `ErrorCode::LeaseConflictBlocked` を返す。
    FailFast,
}

/// 排他リース台帳レコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseRecord {
    pub lease_id: String,
    pub key: LeaseKey,
    pub state: LeaseState,
    #[ts(type = "number")]
    pub lease_epoch: u64,
    pub owner_daemon_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    pub holder_label: String,
    pub conflict_policy: LeaseConflictPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub queue_position: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub conflict_attention_id: Option<String>,
    #[ts(type = "number")]
    pub ttl_ms: u64,
    #[ts(type = "number")]
    pub grace_period_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub acquired_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub grace_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub ended_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub end_reason: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// `(target_id, os_user)` 単位の稼働リースおよび FIFO 待機列スナップショット。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseQueueSnapshot {
    pub target_id: String,
    pub os_user: String,
    #[ts(type = "number")]
    pub current_fencing_epoch: u64,
    pub active_leases: Vec<LeaseRecord>,
    pub queued_leases: Vec<LeaseRecord>,
}

/// Visual Workflow Canvas ノードへ付与する SSH リース保持／待機バッジ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowLeaseBadge {
    pub lease_id: String,
    pub target_id: String,
    pub target_name: String,
    pub os_user: String,
    pub scope: String,
    pub state: LeaseState,
    #[ts(type = "number")]
    pub lease_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub queue_position: Option<u32>,
}

// ---------------------------------------------------------------------------
// Remote / Cloud / Audit ドメイン型
// ---------------------------------------------------------------------------

/// リモート接続トランスポート種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RemoteTransportKind {
    DirectSsh,
    ProxyJump,
    ProxyCommand,
    GcpIap,
    AwsSsmSsh,
    AwsSsmShell,
}

/// リモート認証設定（秘密鍵本文・パスフレーズ平文を一切保持しない）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteAuthConfig {
    #[default]
    SshAgent,
    PrivateKeyFile {
        key_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        passphrase_keyring_ref: Option<String>,
    },
    KeyringPrivateKey {
        keyring_ref: String,
    },
    CloudIamCli,
}

/// SSH サーバーホスト鍵検証ポリシー（既定は厳格照合）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostKeyPolicy {
    #[default]
    StrictKnownHosts,
    AcceptNew,
    PinnedSha256 {
        fingerprint: String,
    },
}

/// リモートターゲット定義レコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteTargetRecord {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    pub name: String,
    pub transport: RemoteTransportKind,
    pub host: String,
    pub port: u16,
    pub default_os_user: String,
    #[serde(default)]
    pub allow_subscopes: bool,
    #[serde(default)]
    pub default_conflict_policy: LeaseConflictPolicy,
    #[ts(type = "number")]
    pub default_ttl_ms: u64,
    #[ts(type = "number")]
    pub default_grace_period_ms: u64,
    pub auth: RemoteAuthConfig,
    #[serde(default)]
    pub host_key_policy: HostKeyPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub jump_target_id: Option<String>,
    #[serde(default)]
    pub proxy_command_argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cloud_preset_id: Option<String>,
    #[serde(default)]
    #[ts(type = "Record<string, string>")]
    pub cloud_params: BTreeMap<String, String>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// リモート操作・リース監査アクション種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAuditAction {
    LeaseAcquire,
    LeaseHeartbeat,
    LeaseRelease,
    LeaseRevoke,
    LeaseExpire,
    TargetTest,
    RemoteExec,
    SftpListDir,
    SftpStat,
    SftpReadFile,
    SftpWriteFile,
    SftpMkdir,
    SftpRemove,
    SftpRename,
    PortForwardOpen,
    PortForwardClose,
    DbSchemaInspect,
    DbQueryExecute,
}

/// リモート監査ログの実行結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAuditOutcome {
    Ok,
    Denied,
    Fenced,
    Error,
}

/// 秘密情報マスク済みリモート監査ログレコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteAuditLog {
    pub audit_id: String,
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lease_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub lease_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    pub action: RemoteAuditAction,
    pub command_or_path_masked: String,
    pub outcome: RemoteAuditOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub duration_ms: Option<u64>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
}

/// クラウド接続プリセット内の個別プロファイル定義。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CloudPresetProfile {
    pub profile_id: String,
    pub display_name: String,
    pub transport: RemoteTransportKind,
    pub supports_sftp: bool,
    pub command: String,
    #[serde(default)]
    pub args_template: Vec<String>,
    #[serde(default)]
    pub required_params: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub default_port: Option<u16>,
}

/// フォーク境界 #2 (`presets/clouds/*.toml`) のクラウド接続プリセット記述子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CloudPresetDescriptor {
    pub preset_id: String,
    pub display_name: String,
    pub description: String,
    pub auth_layer: AuthLayer,
    #[serde(default)]
    pub required_binaries: Vec<String>,
    pub available: bool,
    #[serde(default)]
    pub missing_binaries: Vec<String>,
    #[serde(default)]
    pub profiles: Vec<CloudPresetProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub unsupported_notice_i18n_key: Option<String>,
}

// ---------------------------------------------------------------------------
// SFTP ドメイン型
// ---------------------------------------------------------------------------

/// SFTP エントリ種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum SftpEntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

/// SFTP ファイル・ディレクトリ属性。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpEntry {
    pub name: String,
    pub path: String,
    pub kind: SftpEntryKind,
    #[ts(type = "number")]
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub permissions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub modified_at_ms: Option<u64>,
}

// ---------------------------------------------------------------------------
// 対象 DB Inspector ドメイン型
// ---------------------------------------------------------------------------

/// 対象 DB エンジン種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum DbEngineKind {
    Sqlite,
    Postgres,
    Mysql,
}

/// 対象 DB への接続トンネル設定。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DbTunnelConfig {
    #[default]
    Direct,
    ViaSshLease {
        target_id: String,
        os_user: String,
        scope: String,
        remote_host: String,
        remote_port: u16,
    },
}

/// 対象 DB 接続プロファイルレコード（パスワード平文を保持せず OS キーリング参照のみ保持）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbProfileRecord {
    pub profile_id: String,
    pub workspace_id: String,
    pub name: String,
    pub engine: DbEngineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub port: Option<u16>,
    pub database_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sqlite_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub password_keyring_ref: Option<String>,
    #[serde(default)]
    pub tunnel: DbTunnelConfig,
    #[serde(default)]
    pub read_only_mode: bool,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// SQL が `WriteGated`（承認必須）と判定された理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WriteGateReason {
    MutatingDml,
    DdlStatement,
    MultiStatement,
    CteWithMutation,
    SelectInto,
    LockingRead,
    AdministrativeOrSideEffect,
    ParseFailed,
}

/// Fail-Closed SQL 分類結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SqlClassification {
    ReadOnly {
        statement_kind: String,
    },
    WriteGated {
        reason: WriteGateReason,
        #[serde(default)]
        statement_kinds: Vec<String>,
    },
}

/// DB カラム情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    #[serde(default)]
    pub is_primary_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub default_expr: Option<String>,
}

/// DB 外部キー情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbForeignKeyInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
}

/// DB インデックス情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbIndexInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

/// DB テーブルスキーマ情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbTableSchema {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub schema: Option<String>,
    pub name: String,
    #[serde(default)]
    pub columns: Vec<DbColumnInfo>,
    #[serde(default)]
    pub foreign_keys: Vec<DbForeignKeyInfo>,
    #[serde(default)]
    pub indexes: Vec<DbIndexInfo>,
}

/// `db.inspect_schema` の結果スナップショット。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbSchemaSnapshot {
    pub profile_id: String,
    pub engine: DbEngineKind,
    #[serde(default)]
    pub tables: Vec<DbTableSchema>,
    #[ts(type = "number")]
    pub inspected_at_ms: u64,
}

/// `db.query` の実行結果または承認待ち応答。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DbQueryOutcome {
    Executed {
        columns: Vec<DbColumnInfo>,
        #[ts(type = "JsonValue[][]")]
        rows: Vec<Vec<Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        rows_affected: Option<u64>,
        truncated: bool,
        #[ts(type = "number")]
        elapsed_ms: u64,
    },
    ApprovalPending {
        attention_id: String,
        classification: SqlClassification,
        sql_sha256: String,
    },
}

// ---------------------------------------------------------------------------
// Remote RPC Params / Result
// ---------------------------------------------------------------------------

/// `remote.preset.list` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(type = "Record<string, never>")]
pub struct RemotePresetListParams {}

/// `remote.preset.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CloudPresetListResult {
    pub presets: Vec<CloudPresetDescriptor>,
}

/// `remote.target.list` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteTargetListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
}

/// `remote.target.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteTargetListResult {
    pub targets: Vec<RemoteTargetRecord>,
}

/// `remote.target.create` RPC パラメータ型（秘密入力は `Debug` で常に赤塗りする）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteTargetCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    pub name: String,
    pub transport: RemoteTransportKind,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub default_os_user: String,
    #[serde(default)]
    pub allow_subscopes: bool,
    #[serde(default)]
    pub default_conflict_policy: LeaseConflictPolicy,
    #[serde(default = "default_lease_ttl_ms")]
    #[ts(type = "number")]
    pub default_ttl_ms: u64,
    #[serde(default = "default_lease_grace_period_ms")]
    #[ts(type = "number")]
    pub default_grace_period_ms: u64,
    #[serde(default)]
    pub auth: RemoteAuthConfig,
    #[serde(default)]
    pub host_key_policy: HostKeyPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub jump_target_id: Option<String>,
    #[serde(default)]
    pub proxy_command_argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cloud_preset_id: Option<String>,
    #[serde(default)]
    #[ts(type = "Record<string, string>")]
    pub cloud_params: BTreeMap<String, String>,
    /// OS キーリング保存用の一時パスフレーズ（DB 保存・RPC 返却禁止）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub passphrase: Option<String>,
    /// OS キーリング保存用の一時秘密鍵 PEM（DB 保存・RPC 返却禁止）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub private_key_pem: Option<String>,
}

impl fmt::Debug for RemoteTargetCreateParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteTargetCreateParams")
            .field("workspace_id", &self.workspace_id)
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("default_os_user", &self.default_os_user)
            .field("allow_subscopes", &self.allow_subscopes)
            .field("default_conflict_policy", &self.default_conflict_policy)
            .field("default_ttl_ms", &self.default_ttl_ms)
            .field("default_grace_period_ms", &self.default_grace_period_ms)
            .field("auth", &self.auth)
            .field("host_key_policy", &self.host_key_policy)
            .field("jump_target_id", &self.jump_target_id)
            .field("proxy_command_argv", &self.proxy_command_argv)
            .field("cloud_preset_id", &self.cloud_preset_id)
            .field("cloud_params", &self.cloud_params)
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "private_key_pem",
                &self.private_key_pem.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// `remote.target.update` RPC パラメータ型（秘密入力は `Debug` で常に赤塗りする）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteTargetUpdateParams {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub transport: Option<RemoteTransportKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub default_os_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub allow_subscopes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub default_conflict_policy: Option<LeaseConflictPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub default_ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub default_grace_period_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub auth: Option<RemoteAuthConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host_key_policy: Option<HostKeyPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub jump_target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub proxy_command_argv: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cloud_preset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "Record<string, string>")]
    pub cloud_params: Option<BTreeMap<String, String>>,
    /// OS キーリング更新用の一時パスフレーズ（DB 保存・RPC 返却禁止）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub passphrase: Option<String>,
    /// OS キーリング更新用の一時秘密鍵 PEM（DB 保存・RPC 返却禁止）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub private_key_pem: Option<String>,
}

impl fmt::Debug for RemoteTargetUpdateParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteTargetUpdateParams")
            .field("target_id", &self.target_id)
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("default_os_user", &self.default_os_user)
            .field("allow_subscopes", &self.allow_subscopes)
            .field("default_conflict_policy", &self.default_conflict_policy)
            .field("default_ttl_ms", &self.default_ttl_ms)
            .field("default_grace_period_ms", &self.default_grace_period_ms)
            .field("auth", &self.auth)
            .field("host_key_policy", &self.host_key_policy)
            .field("jump_target_id", &self.jump_target_id)
            .field("proxy_command_argv", &self.proxy_command_argv)
            .field("cloud_preset_id", &self.cloud_preset_id)
            .field("cloud_params", &self.cloud_params)
            .field(
                "passphrase",
                &self.passphrase.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "private_key_pem",
                &self.private_key_pem.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// `remote.target.delete` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteTargetDeleteParams {
    pub target_id: String,
}

/// `remote.target.delete` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteTargetDeleteResult {
    pub deleted: bool,
}

/// `remote.target.test` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteTargetTestParams {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub os_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub timeout_ms: Option<u64>,
}

/// `remote.target.test` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteTargetTestResult {
    pub reachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub server_fingerprint_sha256: Option<String>,
    #[ts(type = "number")]
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub message: Option<String>,
}

/// `remote.exec` RPC パラメータ型（`lease_token` 必須）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteExecParams {
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    pub lease_token: LeaseToken,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub timeout_ms: Option<u64>,
}

/// `remote.exec` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    #[ts(type = "number")]
    pub duration_ms: u64,
    #[serde(default)]
    pub truncated: bool,
}

/// `remote.audit.list` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteAuditListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lease_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub before_created_at_ms: Option<u64>,
}

/// `remote.audit.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RemoteAuditListResult {
    pub entries: Vec<RemoteAuditLog>,
    pub has_more: bool,
}

// ---------------------------------------------------------------------------
// Lease RPC Params / Result
// ---------------------------------------------------------------------------

/// `lease.acquire` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseAcquireParams {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub os_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    pub holder_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub conflict_policy: Option<LeaseConflictPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub grace_period_ms: Option<u64>,
}

/// `lease.acquire` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseAcquireResult {
    pub lease: LeaseRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub token: Option<LeaseToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub queue_position: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub conflict_attention_id: Option<String>,
}

/// `lease.heartbeat` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseHeartbeatParams {
    pub token: LeaseToken,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub extend_ttl_ms: Option<u64>,
}

/// `lease.release` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseReleaseParams {
    pub token: LeaseToken,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<String>,
}

/// `lease.revoke` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseRevokeParams {
    pub lease_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<String>,
}

/// `lease.revoke` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseRevokeResult {
    pub revoked: LeaseRecord,
    #[ts(type = "number")]
    pub new_fencing_epoch: u64,
    #[serde(default)]
    pub promoted_leases: Vec<LeaseRecord>,
}

/// `lease.list` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub os_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub state: Option<LeaseState>,
    #[serde(default)]
    pub include_ended: bool,
}

/// `lease.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseListResult {
    pub leases: Vec<LeaseRecord>,
}

/// `lease.queue` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseQueueParams {
    pub target_id: String,
    pub os_user: String,
}

// ---------------------------------------------------------------------------
// SFTP RPC Params / Result（全 7 メソッドで `lease_token` 必須）
// ---------------------------------------------------------------------------

/// `sftp.list_dir` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpListDirParams {
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    pub lease_token: LeaseToken,
    pub path: String,
}

/// `sftp.list_dir` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpListDirResult {
    pub path: String,
    pub entries: Vec<SftpEntry>,
}

/// `sftp.stat` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpStatParams {
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    pub lease_token: LeaseToken,
    pub path: String,
}

/// `sftp.read_file` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpReadFileParams {
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    pub lease_token: LeaseToken,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub max_bytes: Option<u32>,
}

/// `sftp.read_file` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpReadFileResult {
    pub path: String,
    pub content_base64: String,
    #[ts(type = "number")]
    pub bytes_read: u64,
    #[ts(type = "number")]
    pub total_size_bytes: u64,
    pub eof: bool,
}

/// `sftp.write_file` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpWriteFileParams {
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    pub lease_token: LeaseToken,
    pub path: String,
    pub content_base64: String,
    #[serde(default)]
    pub create_parents: bool,
    #[serde(default)]
    pub atomic: bool,
}

/// `sftp.write_file` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpWriteFileResult {
    pub path: String,
    #[ts(type = "number")]
    pub bytes_written: u64,
}

/// `sftp.mkdir` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpMkdirParams {
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    pub lease_token: LeaseToken,
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
}

/// `sftp.remove` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpRemoveParams {
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    pub lease_token: LeaseToken,
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
}

/// `sftp.rename` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpRenameParams {
    pub target_id: String,
    pub os_user: String,
    pub scope: String,
    pub lease_token: LeaseToken,
    pub from_path: String,
    pub to_path: String,
}

/// SFTP 変更系 RPC（`mkdir` / `remove` / `rename`）共通結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SftpMutationResult {
    pub ok: bool,
    pub path: String,
}

// ---------------------------------------------------------------------------
// DB Inspector RPC Params / Result
// ---------------------------------------------------------------------------

/// `db.profile.list` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbProfileListParams {
    pub workspace_id: String,
}

/// `db.profile.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbProfileListResult {
    pub profiles: Vec<DbProfileRecord>,
}

/// `db.profile.create` RPC パラメータ型（`password` は `Debug` で常に赤塗りする）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbProfileCreateParams {
    pub workspace_id: String,
    pub name: String,
    pub engine: DbEngineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub port: Option<u16>,
    pub database_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sqlite_path: Option<String>,
    /// OS キーリング保存用の一時パスワード（DB 保存・RPC 返却禁止）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub password: Option<String>,
    #[serde(default)]
    pub tunnel: DbTunnelConfig,
    #[serde(default)]
    pub read_only_mode: bool,
}

impl fmt::Debug for DbProfileCreateParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbProfileCreateParams")
            .field("workspace_id", &self.workspace_id)
            .field("name", &self.name)
            .field("engine", &self.engine)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database_name", &self.database_name)
            .field("username", &self.username)
            .field("sqlite_path", &self.sqlite_path)
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field("tunnel", &self.tunnel)
            .field("read_only_mode", &self.read_only_mode)
            .finish()
    }
}

/// `db.profile.delete` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbProfileDeleteParams {
    pub workspace_id: String,
    pub profile_id: String,
}

/// `db.profile.delete` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbProfileDeleteResult {
    pub deleted: bool,
}

/// `db.inspect_schema` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbInspectSchemaParams {
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub table_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lease_token: Option<LeaseToken>,
}

/// `db.classify_sql` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbClassifySqlParams {
    pub engine: DbEngineKind,
    pub sql: String,
}

/// `db.query` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DbQueryParams {
    pub profile_id: String,
    pub sql: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub max_rows: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lease_token: Option<LeaseToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub approval_attention_id: Option<String>,
}
