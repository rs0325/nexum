//! Nexum 共有 RPC / イベント / 稼働情報契約。
//!
//! 本クレートは Rust と TypeScript (`packages/rpc-types`) の単一正本です。

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

pub mod fs_browser;
pub mod glossary;
pub mod harness;
pub mod inspector;
pub mod peer_group;
pub mod project;
pub mod provider_connection;
pub mod remote;
pub mod remote_pwa;
pub mod resources;

pub use fs_browser::*;
pub use glossary::*;
pub use harness::*;
pub use inspector::*;
pub use peer_group::*;
pub use project::*;
pub use provider_connection::*;
pub use remote::*;
pub use remote_pwa::*;
pub use resources::*;

/// 全マイルストーン横断の JSON-RPC メソッド定数。
pub mod rpc_methods {
    pub const SESSION_STEER: &str = "session.steer";
    pub const SESSION_RESTART: &str = "session.restart";

    pub use crate::fs_browser::rpc_methods::*;
    pub use crate::glossary::rpc_methods::*;
    pub use crate::harness::rpc_methods::*;
    pub use crate::inspector::rpc_methods::*;
    pub use crate::peer_group::rpc_methods::*;
    pub use crate::project::rpc_methods::*;
    pub use crate::provider_connection::rpc_methods::*;
    pub use crate::remote::rpc_methods::*;
    pub use crate::remote_pwa::rpc_methods::*;
    pub use crate::resources::rpc_methods::*;
}

/// JSON-RPC プロトコルバージョン定数。
pub const JSONRPC_VERSION: &str = "2.0";

/// 構造化エラーコード（フロントエンド i18n と対応付けるための安定識別子）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Unauthorized,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    InternalError,
    NotFound,
    Conflict,
    PathDenied,
    DriverUnavailable,
    GitOperationFailed,
    PtyError,
    UnsupportedTarget,
    SecretStoreUnavailable,
    SecretNotConfigured,
    AuthBoundaryViolation,
    InvalidHarnessConfig,
    InvalidWorkflowDag,
    HookExecutionFailed,
    LeaseFencingRejected,
    LeaseConflictBlocked,
    RemoteConnectionFailed,
    DbOperationFailed,
    PairingExpiredOrInvalid,
    WebauthnVerificationFailed,
    PasskeyCloneDetected,
    ForbiddenOrigin,
    SsrfBlocked,
    ImportParseFailed,
    PermissionDenied,
    PeerUnavailable,
    PeerInviteInvalid,
}

/// JSON-RPC 2.0 リクエスト封筒。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[ts(type = "JsonValue")]
    pub id: Value,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "JsonValue")]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 エラーオブジェクト。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct JsonRpcError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "JsonValue")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 レスポンス封筒。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[ts(type = "JsonValue")]
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "JsonValue")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    /// 成功レスポンスを生成する。
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: Some(result),
            error: None,
        }
    }

    /// エラーレスポンスを生成する。
    pub fn err(
        id: Value,
        code: ErrorCode,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

/// `GET /health` 応答型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub pid: u32,
    #[ts(type = "number")]
    pub uptime_ms: u64,
}

/// `system.ping` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemPingResult {
    pub pong: bool,
    #[ts(type = "number")]
    pub server_time_ms: u64,
}

/// `system.info` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemInfoResult {
    pub app_name: String,
    pub daemon_name: String,
    pub version: String,
    pub pid: u32,
    #[ts(type = "number")]
    pub uptime_ms: u64,
}

/// `system.shutdown` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemShutdownParams {
    /// `true` の場合、稼働中の `nexum-worker`（セッション・PTY）へ停止シグナルを送らずデタッチしたまま `nexumd` 本体のみを終了する。
    /// 省略時または `false` の場合は従来どおり全ワーカーをクリーン停止してから終了する。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub preserve_workers: Option<bool>,
}

/// `system.shutdown` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SystemShutdownResult {
    pub shutting_down: bool,
}

/// SSH リース実行におけるフェンシングトークン契約（共有契約 #3）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LeaseToken {
    pub lease_id: String,
    #[ts(type = "number")]
    pub lease_epoch: u64,
}

/// ローカル実行と SSH リース先実行の最小抽象（共有契約 #3）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionTarget {
    Local {
        working_dir: String,
    },
    SshLease {
        target_id: String,
        os_user: String,
        working_dir: String,
        lease: LeaseToken,
    },
}

/// 認証境界（定額プラン CLI / OS キーリング API キーまたは IAM / モックの分離）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum AuthLayer {
    /// 公式 CLI の定額プラン / ローカルログイン認証（従量 API キー環境変数の注入・フォールバック禁止）。
    PlanCli,
    /// OS キーリング API キーまたはクラウド IAM 直結（内蔵ハーネス用）。
    ApiKeyOrIam,
    /// テスト専用モック（外部通信・課金なし）。
    Mock,
}

/// ドライバー機能フラグ契約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DriverCapabilities {
    pub supports_streaming: bool,
    pub supports_native_resume: bool,
    pub supports_fork_session: bool,
    pub supports_cancel: bool,
    pub supports_remote_target: bool,
    #[serde(default)]
    pub supports_mid_turn_steer: bool,
    pub auth_layer: AuthLayer,
}

/// ドライバーのローカル利用可否状態（課金通信なしで CLI 解決結果のみを返す）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DriverAvailability {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resolved_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<String>,
}

/// `driver.list` が返す単一ドライバー記述子。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DriverDescriptor {
    pub driver_id: String,
    pub display_name: String,
    pub capabilities: DriverCapabilities,
    pub availability: DriverAvailability,
}

/// `driver.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DriverListResult {
    pub drivers: Vec<DriverDescriptor>,
}

/// 登録済みワークスペースレコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceRecord {
    pub workspace_id: String,
    pub name: String,
    pub root_path: String,
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub dock_layout_json: Option<String>,
    #[serde(default)]
    #[ts(type = "number")]
    pub sort_order: i64,
    #[serde(default)]
    pub is_collapsed: bool,
    // ワークスペースなし（Scratch）用の一時ワークスペースかどうか。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_scratch: Option<bool>,
    // ワークスペースの `root_path` がローカルディスク上で消失（削除・移動）しているかどうか。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub root_missing: Option<bool>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

impl WorkspaceRecord {
    /// Scratch（ワークスペースなし）用の一時ワークスペースかどうかを返す（未指定時は `false`）。
    pub fn is_scratch_workspace(&self) -> bool {
        self.is_scratch.unwrap_or(false)
    }
}

/// `workspace.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceListResult {
    pub workspaces: Vec<WorkspaceRecord>,
}

/// `workspace.create` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default)]
    pub root_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub is_scratch: Option<bool>,
}

/// `workspace.rebind` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceRebindParams {
    pub workspace_id: String,
    pub new_root_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub update_name: Option<bool>,
}

/// `workspace.delete` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceDeleteParams {
    pub workspace_id: String,
}

/// `workspace.delete` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceDeleteResult {
    pub deleted: bool,
}

/// `workspace.update_layout` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceUpdateLayoutParams {
    pub workspace_id: String,
    pub dock_layout_json: String,
}

/// `workspace.update_layout` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkspaceUpdateLayoutResult {
    pub updated: bool,
}

/// Git worktree 情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeInfo {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub head_commit: Option<String>,
    pub is_main: bool,
    pub is_bare: bool,
    pub is_detached: bool,
}

/// `worktree.list` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeListParams {
    pub workspace_id: String,
}

/// `worktree.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeListResult {
    pub worktrees: Vec<WorktreeInfo>,
}

/// `worktree.create` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeCreateParams {
    pub workspace_id: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub create_branch: bool,
}

/// `worktree.remove` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeRemoveParams {
    pub workspace_id: String,
    pub worktree_path: String,
    #[serde(default)]
    pub force: bool,
}

/// `worktree.remove` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeRemoveResult {
    pub removed: bool,
}

/// Worktree 差分ファイル統計。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeDiffFileStat {
    pub path: String,
    pub additions: u32,
    pub deletions: u32,
    pub is_binary: bool,
}

/// `worktree.diff` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeDiffParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub staged: bool,
}

/// `worktree.diff` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeDiffResult {
    pub worktree_path: String,
    pub staged: bool,
    pub diff_text: String,
    pub truncated: bool,
    #[ts(type = "number")]
    pub total_bytes: u64,
    pub files: Vec<WorktreeDiffFileStat>,
}

/// 注意項目（Attention Queue）の種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    ToolApproval,
    ClarificationQuestion,
    LeaseConflict,
    SecretInput,
    StageOrBudgetGate,
    AgentTask,
}

/// 注意項目（Attention Queue）のステータス。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum AttentionStatus {
    Pending,
    Resolved,
    Dismissed,
    Expired,
}

/// 注意項目の選択肢トーン。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum AttentionOptionTone {
    ApproveOnce,
    ApproveAlways,
    Deny,
    Neutral,
}

/// 注意項目の単一選択肢。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionOption {
    pub option_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    pub tone: AttentionOptionTone,
}

/// 注意項目への解決決定（RPC 入力およびインメモリ直接配送用）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttentionDecision {
    Approve,
    ApproveAlways,
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        reason: Option<String>,
    },
    SelectOption {
        option_id: String,
    },
    TextResponse {
        text: String,
    },
    /// 秘密情報入力（RPC 入力およびインメモリ直接配送専用。永続化・ログ出力禁止）。
    SecretResponse {
        value: String,
    },
}

impl fmt::Debug for AttentionDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Approve => f.write_str("Approve"),
            Self::ApproveAlways => f.write_str("ApproveAlways"),
            Self::Deny { reason } => f.debug_struct("Deny").field("reason", reason).finish(),
            Self::SelectOption { option_id } => f
                .debug_struct("SelectOption")
                .field("option_id", option_id)
                .finish(),
            Self::TextResponse { text } => f
                .debug_struct("TextResponse")
                .field("text_len", &text.chars().count())
                .finish(),
            Self::SecretResponse { .. } => f
                .debug_struct("SecretResponse")
                .field("value", &"[redacted]")
                .finish(),
        }
    }
}

impl AttentionDecision {
    /// 永続化・UI 表示向けの安全な解決要約文字列を生成する。
    pub fn to_safe_resolution_summary(&self, item_kind: AttentionKind) -> String {
        if item_kind == AttentionKind::SecretInput {
            return match self {
                Self::Deny { .. } => "denied".to_owned(),
                _ => "[redacted]".to_owned(),
            };
        }

        match self {
            Self::Approve => "approved".to_owned(),
            Self::ApproveAlways => "approved_always".to_owned(),
            Self::Deny { reason } => {
                match reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(trimmed) => format!("denied: {trimmed}"),
                    None => "denied".to_owned(),
                }
            }
            Self::SelectOption { option_id } => format!("selected:{option_id}"),
            Self::TextResponse { text } => {
                let trimmed = text.trim();
                let mut chars = trimmed.chars();
                let head: String = chars.by_ref().take(120).collect();
                if chars.next().is_some() {
                    format!("{head}\u{2026}")
                } else {
                    head
                }
            }
            Self::SecretResponse { .. } => "[redacted]".to_owned(),
        }
    }
}

/// 注意項目（Attention Queue）レコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionItem {
    pub attention_id: String,
    pub workspace_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub turn_id: Option<String>,
    pub kind: AttentionKind,
    pub status: AttentionStatus,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub payload_json: Option<String>,
    #[serde(default)]
    pub options: Vec<AttentionOption>,
    pub blocked_downstream_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resolution_summary: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub resolved_at_ms: Option<u64>,
}

/// `attention.list` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub status: Option<AttentionStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
}

/// `attention.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionListResult {
    pub items: Vec<AttentionItem>,
}

/// `attention.resolve` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionResolveParams {
    pub attention_id: String,
    pub decision: AttentionDecision,
}

/// `attention.resolve` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionResolveResult {
    pub item: AttentionItem,
}

/// `attention.dismiss` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionDismissParams {
    pub attention_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<String>,
}

/// `attention.dismiss` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionDismissResult {
    pub item: AttentionItem,
}

/// `attention.create_task` RPC パラメータ型（エージェントまたはクライアントが確認タスクを起票する）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionCreateTaskParams {
    pub session_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub options: Option<Vec<AttentionOption>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub turn_id: Option<String>,
}

/// `attention.create_task` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AttentionCreateTaskResult {
    pub item: AttentionItem,
}

/// Visual Workflow Canvas ノードの状態トーン。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowNodeTone {
    Running,
    Attention,
    LeaseWait,
    Done,
    Error,
}

/// Canvas ノードの座標。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, TS)]
pub struct CanvasPosition {
    pub x: f64,
    pub y: f64,
}

/// Canvas ビューポート状態。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, TS)]
pub struct CanvasViewport {
    pub x: f64,
    pub y: f64,
    pub zoom: f64,
}

/// Visual Workflow Canvas ノード。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct WorkflowNode {
    pub node_id: String,
    pub node_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub subtitle: Option<String>,
    pub tone: WorkflowNodeTone,
    pub session_status: SessionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub active_attention_id: Option<String>,
    pub pending_attention_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub position: Option<CanvasPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lease_badge: Option<WorkflowLeaseBadge>,
}

/// Visual Workflow Canvas エッジ種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowEdgeKind {
    ParentChild,
    StageDependency,
}

/// Visual Workflow Canvas エッジ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowEdge {
    pub edge_id: String,
    pub workspace_id: String,
    pub source_node_id: String,
    pub target_node_id: String,
    pub kind: WorkflowEdgeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub label: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
}

/// Visual Workflow Canvas レイアウト永続化レコード。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct CanvasLayout {
    pub workspace_id: String,
    #[ts(type = "Record<string, CanvasPosition>")]
    pub positions: BTreeMap<String, CanvasPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub viewport: Option<CanvasViewport>,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// `canvas.get_graph` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct CanvasGetGraphParams {
    pub workspace_id: String,
}

/// `canvas.get_graph` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct CanvasGetGraphResult {
    pub workspace_id: String,
    pub nodes: Vec<WorkflowNode>,
    pub edges: Vec<WorkflowEdge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub layout: Option<CanvasLayout>,
}

/// `canvas.save_layout` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct CanvasSaveLayoutParams {
    pub workspace_id: String,
    #[ts(type = "Record<string, CanvasPosition>")]
    pub positions: BTreeMap<String, CanvasPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub viewport: Option<CanvasViewport>,
}

/// `canvas.save_layout` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct CanvasSaveLayoutResult {
    pub layout: CanvasLayout,
}

/// セッション状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    Running,
    Error,
    Stopped,
}

/// ターン終了理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum TurnStopReason {
    Completed,
    Cancelled,
    Error,
}

/// エージェントセッションのアクセス権モード。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// すべての重要操作で承認を要求する（安全側既定値）。
    #[default]
    ApprovalRequired,
    /// ファイル編集は自動承認し、コマンド実行等は承認を要求する。
    AutoEdit,
    /// ワークスペース内の標準的な編集・コマンド実行を自動承認する。
    Auto,
    /// サンドボックス制約を含め完全アクセスを許可する。
    FullAccess,
    /// 計画・調査のみを許可し、書き込みや破壊的操作を行わない。
    Plan,
}

impl PermissionMode {
    /// DB 永続化・シリアライズ用の安定文字列を返す。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ApprovalRequired => "approval_required",
            Self::AutoEdit => "auto_edit",
            Self::Auto => "auto",
            Self::FullAccess => "full_access",
            Self::Plan => "plan",
        }
    }

    /// DB 保存値から `PermissionMode` へ復元する（未知値は安全側 `ApprovalRequired` へフォールバック）。
    pub fn from_db_str(raw: &str) -> Self {
        match raw.trim() {
            "approval_required" => Self::ApprovalRequired,
            "auto_edit" => Self::AutoEdit,
            "auto" => Self::Auto,
            "full_access" => Self::FullAccess,
            "plan" => Self::Plan,
            _ => Self::ApprovalRequired,
        }
    }
}

/// ドライバーへのターン入力契約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DriverTurnInput {
    pub turn_id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<StagedAttachment>,
}

/// エージェントセッション概要レコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSummary {
    pub session_id: String,
    pub workspace_id: String,
    pub driver_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub external_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_session_id: Option<String>,
    pub title: String,
    pub status: SessionStatus,
    pub target: ExecutionTarget,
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
    pub permission_mode: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    #[serde(default)]
    #[ts(type = "number")]
    pub sort_order: i64,
    #[serde(default)]
    #[ts(type = "number")]
    pub project_sort_order: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub completed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub last_turn_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub last_output_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub harness_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub harness_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workflow_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workflow_stage_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_error: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

impl SessionSummary {
    /// 有効なアクセス権モードを返す（未指定時は安全側 `PermissionMode::ApprovalRequired`）。
    pub fn effective_permission_mode(&self) -> PermissionMode {
        self.permission_mode.unwrap_or_default()
    }
}

/// `session.list` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub include_completed: Option<bool>,
}

/// `session.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionListResult {
    pub sessions: Vec<SessionSummary>,
}

/// `session.create` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    pub driver_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub resume_external_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub fork_session: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub permission_mode: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub harness_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub harness_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workflow_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workflow_stage_id: Option<String>,
}

/// `session.send_turn` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSendTurnParams {
    pub session_id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub attachments: Option<Vec<PromptAttachmentInput>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<String>,
}

/// `session.send_turn` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSendTurnResult {
    pub turn_id: String,
    #[ts(type = "number")]
    pub accepted_seq_id: u64,
}

/// `session.steer` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSteerParams {
    pub session_id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub attachments: Option<Vec<PromptAttachmentInput>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<String>,
}

/// `session.steer` の配送結果種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum SessionSteerDelivery {
    /// 実行中の既存ターンへ途中注入された。
    Steered,
    /// 要求到達時点でターンが終了済みだったため新規ターンとして開始された。
    StartedNewTurn,
}

/// `session.steer` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSteerResult {
    pub turn_id: String,
    #[ts(type = "number")]
    pub accepted_seq_id: u64,
    pub delivery: SessionSteerDelivery,
}

/// `session.cancel_turn` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCancelTurnParams {
    pub session_id: String,
}

/// `session.cancel_turn` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCancelTurnResult {
    pub cancelled: bool,
}

/// `session.stop` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionStopParams {
    pub session_id: String,
}

/// `session.stop` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionStopResult {
    pub stopped: bool,
}

/// `session.restart` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionRestartParams {
    pub session_id: String,
}

/// `session.restart` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionRestartResult {
    pub session: SessionSummary,
    pub restarted_runtime: bool,
}

/// 外部ドライバー・内蔵ハーネス共通の正規化エージェントイベント（全 15 バリアント）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NormalizedAgentEvent {
    ExternalSessionBound {
        external_session_id: String,
    },
    UserMessage {
        turn_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        attachments: Option<Vec<StagedAttachment>>,
    },
    TurnStarted {
        turn_id: String,
    },
    TextDelta {
        turn_id: String,
        delta: String,
    },
    ThoughtDelta {
        turn_id: String,
        delta: String,
    },
    ToolCallRequested {
        turn_id: String,
        call_id: String,
        tool_name: String,
        arguments_json: String,
    },
    ToolCallOutputDelta {
        turn_id: String,
        call_id: String,
        delta: String,
    },
    ToolCallCompleted {
        turn_id: String,
        call_id: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        summary: Option<String>,
    },
    AttentionRequired {
        turn_id: String,
        attention_id: String,
        reason: String,
        #[serde(
            rename = "attention_kind",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        #[ts(optional)]
        kind: Option<AttentionKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        payload_json: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<AttentionOption>,
    },
    LeaseRequired {
        turn_id: String,
        target_id: String,
        os_user: String,
        scope: String,
    },
    ContextCompacted {
        summary: String,
    },
    SubagentLinked {
        child_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        role: Option<String>,
    },
    UsageReported {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        turn_id: Option<String>,
        #[ts(type = "number")]
        input_tokens: u64,
        #[ts(type = "number")]
        output_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        cached_input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        cache_creation_input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional, type = "number")]
        cost_microdollars: Option<u64>,
    },
    TurnFinished {
        turn_id: String,
        stop_reason: TurnStopReason,
    },
    SessionError {
        code: String,
        message: String,
    },
}

impl NormalizedAgentEvent {
    /// イベント種別のスネークケース識別子を返す。
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::ExternalSessionBound { .. } => "external_session_bound",
            Self::UserMessage { .. } => "user_message",
            Self::TurnStarted { .. } => "turn_started",
            Self::TextDelta { .. } => "text_delta",
            Self::ThoughtDelta { .. } => "thought_delta",
            Self::ToolCallRequested { .. } => "tool_call_requested",
            Self::ToolCallOutputDelta { .. } => "tool_call_output_delta",
            Self::ToolCallCompleted { .. } => "tool_call_completed",
            Self::AttentionRequired { .. } => "attention_required",
            Self::LeaseRequired { .. } => "lease_required",
            Self::ContextCompacted { .. } => "context_compacted",
            Self::SubagentLinked { .. } => "subagent_linked",
            Self::UsageReported { .. } => "usage_reported",
            Self::TurnFinished { .. } => "turn_finished",
            Self::SessionError { .. } => "session_error",
        }
    }

    /// 紐づくターン ID が存在する場合は返す。
    pub fn turn_id(&self) -> Option<&str> {
        match self {
            Self::UserMessage { turn_id, .. }
            | Self::TurnStarted { turn_id }
            | Self::TextDelta { turn_id, .. }
            | Self::ThoughtDelta { turn_id, .. }
            | Self::ToolCallRequested { turn_id, .. }
            | Self::ToolCallOutputDelta { turn_id, .. }
            | Self::ToolCallCompleted { turn_id, .. }
            | Self::AttentionRequired { turn_id, .. }
            | Self::LeaseRequired { turn_id, .. }
            | Self::TurnFinished { turn_id, .. } => Some(turn_id.as_str()),
            Self::UsageReported { turn_id, .. } => turn_id.as_deref(),
            Self::ExternalSessionBound { .. }
            | Self::ContextCompacted { .. }
            | Self::SubagentLinked { .. }
            | Self::SessionError { .. } => None,
        }
    }
}

/// 永続化済みセッションイベント。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PersistedSessionEvent {
    #[ts(type = "number")]
    pub seq_id: u64,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub turn_id: Option<String>,
    pub event: NormalizedAgentEvent,
    #[ts(type = "number")]
    pub created_at_ms: u64,
}

/// `session.events` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionEventsParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub after_seq_id: Option<u64>,
    /// 指定時は `seq_id < before_seq_id` を対象とする過去チャンク取得上限カーソル。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub before_seq_id: Option<u64>,
    /// 指定時は対象範囲の末尾側から指定アイテム数（ユニーク `turn_id` + タイムライン通知）を含むターン先頭境界へ開始位置を合わせる。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tail_items: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
}

/// `session.events` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionEventsResult {
    pub events: Vec<PersistedSessionEvent>,
    pub has_more: bool,
    /// `tail_items` 適用時に開始境界より過去側に残っているタイムラインアイテム数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub older_item_count: Option<u64>,
    /// 今回の対象範囲の開始境界 `seq_id`（次回の `before_seq_id` に渡すカーソル）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub oldest_seq_id: Option<u64>,
    /// サニタイズ等で `events` が空になったページでも次ページへ進むための末尾 `seq_id` カーソル。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub next_after_seq_id: Option<u64>,
}

/// `session.search` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSearchParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
}

/// `session.search` の単一ヒット項目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub workspace_id: String,
    pub session_title: String,
    pub turn_id: String,
    pub role: String,
    pub snippet: String,
    #[ts(type = "number")]
    pub seq_id: u64,
    #[ts(type = "number")]
    pub created_at_ms: u64,
}

/// `session.search` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSearchResult {
    pub hits: Vec<SessionSearchHit>,
}

/// ローカル PTY 端末情報。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyInfo {
    pub pty_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    pub cwd: String,
    pub shell: String,
    pub cols: u16,
    pub rows: u16,
    pub alive: bool,
    #[ts(type = "number")]
    pub created_at_ms: u64,
}

/// `pty.create` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyCreateParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub shell: Option<String>,
}

/// `pty.list` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
}

/// `pty.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyListResult {
    pub ptys: Vec<PtyInfo>,
}

/// `pty.resize` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyResizeParams {
    pub pty_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// `pty.resize` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyResizeResult {
    pub resized: bool,
}

/// `pty.kill` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyKillParams {
    pub pty_id: String,
}

/// `pty.kill` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PtyKillResult {
    pub killed: bool,
}

/// PTY WebSocket クライアント→サーバー制御フレーム（Text JSON）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PtyWsClientControl {
    Resize { cols: u16, rows: u16 },
}

/// PTY WebSocket サーバー→クライアント制御フレーム（Text JSON）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PtyWsServerControl {
    Exited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        exit_code: Option<i32>,
    },
}

/// WebSocket サーバー配信イベント。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DaemonEvent {
    Connected {
        server_version: String,
        #[ts(type = "number")]
        current_seq_id: u64,
    },
    Heartbeat {
        #[ts(type = "number")]
        uptime_ms: u64,
    },
    ReplayCompleted {
        #[ts(type = "number")]
        replayed_count: u64,
        #[ts(type = "number")]
        up_to_seq_id: u64,
    },
    WorkspaceUpdated {
        workspace: WorkspaceRecord,
    },
    WorkspaceDeleted {
        workspace_id: String,
    },
    SessionUpdated {
        session: Box<SessionSummary>,
    },
    AgentEvent {
        session_id: String,
        event: NormalizedAgentEvent,
    },
    AttentionCreated {
        item: Box<AttentionItem>,
    },
    AttentionUpdated {
        item: Box<AttentionItem>,
    },
    CanvasLayoutUpdated {
        layout: Box<CanvasLayout>,
    },
    PtyUpdated {
        pty: PtyInfo,
    },
    PtyExited {
        pty_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        exit_code: Option<i32>,
    },
    HarnessUpdated {
        workspace_id: String,
        summary: Box<HarnessSummary>,
    },
    HarnessDeleted {
        workspace_id: String,
        name: String,
    },
    ProviderKeyUpdated {
        status: ProviderKeyStatus,
    },
    WorkflowRunUpdated {
        run: Box<WorkflowRunDetail>,
    },
    LeaseUpdated {
        lease: Box<LeaseRecord>,
    },
    LeaseQueueUpdated {
        queue: Box<LeaseQueueSnapshot>,
    },
    RemoteAuditLogged {
        entry: Box<RemoteAuditLog>,
    },
    RemoteTargetUpdated {
        target: Box<RemoteTargetRecord>,
    },
    RemoteTargetDeleted {
        target_id: String,
    },
    DbProfileUpdated {
        profile: Box<DbProfileRecord>,
    },
    DbProfileDeleted {
        workspace_id: String,
        profile_id: String,
    },
    RemoteDevicePaired {
        device: PasskeyDeviceRecord,
    },
    RemoteDeviceRevoked {
        device_id: String,
    },
    PushSubscriptionUpdated {
        subscription: PushSubscriptionSummary,
    },
    PushSubscriptionRemoved {
        subscription_id: String,
        reason: String,
    },
    SessionImported {
        import_record: ImportedSessionRecord,
        session: Box<SessionSummary>,
    },
    ProjectUpdated {
        project: ProjectRecord,
    },
    ProjectDeleted {
        project_id: String,
        #[serde(default)]
        unassigned_session_ids: Vec<String>,
    },
    WorkspacesReordered {
        workspaces: Vec<WorkspaceRecord>,
    },
    ProjectsReordered {
        projects: Vec<ProjectRecord>,
    },
    SessionsReordered {
        scope: SessionReorderScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        workspace_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        project_id: Option<String>,
        orders: Vec<SessionOrderEntry>,
    },
    SessionDeleted {
        session_id: String,
        workspace_id: String,
    },
    PtyDeleted {
        pty_id: String,
        workspace_id: String,
    },
    GlossaryUpdated {
        target: GlossaryScopeTarget,
    },
    PeerGroupChanged {
        local_peer: LocalPeerInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        group: Option<Box<PeerGroupRecord>>,
        #[serde(default)]
        members: Vec<PeerMemberSummary>,
    },
    PeerSnapshotSynced {
        peer_id: String,
        peer_name: String,
        #[serde(default)]
        workspaces: Vec<PeerWorkspaceRecord>,
        #[serde(default)]
        sessions: Vec<PeerSessionRecord>,
        #[serde(default)]
        drivers: Vec<DriverDescriptor>,
        #[serde(default)]
        attentions: Vec<PeerAttentionRecord>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        provider_connections: Option<Vec<ProviderConnectionView>>,
    },
    PeerSessionUpdated {
        peer_id: String,
        peer_name: String,
        session: Box<SessionSummary>,
    },
    PeerSessionDeleted {
        peer_id: String,
        session_id: String,
    },
    PeerAgentEvent {
        peer_id: String,
        session_id: String,
        event: NormalizedAgentEvent,
    },
    PeerAttentionUpdated {
        peer_id: String,
        peer_name: String,
        item: Box<AttentionItem>,
    },
    ProviderConnectionsChanged {
        #[ts(type = "number")]
        checked_at_ms: u64,
    },
}

/// WebSocket サーバー配信封筒型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct WsServerEnvelope {
    #[ts(type = "number")]
    pub seq_id: u64,
    #[ts(type = "number")]
    pub timestamp_ms: u64,
    pub event: DaemonEvent,
}

/// デスクトップシェルから WebView へ注入する起動設定契約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct NexumBootstrapConfig {
    pub daemon_http_url: String,
    pub daemon_ws_url: String,
    pub auth_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub launched_at_epoch_ms: Option<u64>,
}

/// `<data_dir>/daemon.json` に書き出す稼働情報ファイル契約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DaemonRuntimeInfo {
    pub pid: u32,
    pub port: u16,
    pub http_url: String,
    pub ws_url: String,
    pub token_path: String,
    pub version: String,
}

/// TypeScript 型定義ファイルを決定論的に生成する。
pub fn render_typescript_definitions() -> String {
    let config = ts_rs::Config::default();
    let decls = [
        ErrorCode::decl(&config),
        JsonRpcRequest::decl(&config),
        JsonRpcError::decl(&config),
        JsonRpcResponse::decl(&config),
        HealthResponse::decl(&config),
        SystemPingResult::decl(&config),
        SystemInfoResult::decl(&config),
        SystemShutdownParams::decl(&config),
        SystemShutdownResult::decl(&config),
        LeaseToken::decl(&config),
        ExecutionTarget::decl(&config),
        AuthLayer::decl(&config),
        DriverCapabilities::decl(&config),
        DriverAvailability::decl(&config),
        DriverDescriptor::decl(&config),
        DriverListResult::decl(&config),
        WorkspaceRecord::decl(&config),
        WorkspaceListResult::decl(&config),
        WorkspaceCreateParams::decl(&config),
        WorkspaceRebindParams::decl(&config),
        WorkspaceDeleteParams::decl(&config),
        WorkspaceDeleteResult::decl(&config),
        WorkspaceUpdateLayoutParams::decl(&config),
        WorkspaceUpdateLayoutResult::decl(&config),
        WorktreeInfo::decl(&config),
        WorktreeListParams::decl(&config),
        WorktreeListResult::decl(&config),
        WorktreeCreateParams::decl(&config),
        WorktreeRemoveParams::decl(&config),
        WorktreeRemoveResult::decl(&config),
        WorktreeDiffFileStat::decl(&config),
        WorktreeDiffParams::decl(&config),
        WorktreeDiffResult::decl(&config),
        AttentionKind::decl(&config),
        AttentionStatus::decl(&config),
        AttentionOptionTone::decl(&config),
        AttentionOption::decl(&config),
        AttentionDecision::decl(&config),
        AttentionItem::decl(&config),
        AttentionListParams::decl(&config),
        AttentionListResult::decl(&config),
        AttentionResolveParams::decl(&config),
        AttentionResolveResult::decl(&config),
        AttentionDismissParams::decl(&config),
        AttentionDismissResult::decl(&config),
        AttentionCreateTaskParams::decl(&config),
        AttentionCreateTaskResult::decl(&config),
        WorkflowNodeTone::decl(&config),
        CanvasPosition::decl(&config),
        CanvasViewport::decl(&config),
        WorkflowNode::decl(&config),
        WorkflowEdgeKind::decl(&config),
        WorkflowEdge::decl(&config),
        CanvasLayout::decl(&config),
        CanvasGetGraphParams::decl(&config),
        CanvasGetGraphResult::decl(&config),
        CanvasSaveLayoutParams::decl(&config),
        CanvasSaveLayoutResult::decl(&config),
        SessionStatus::decl(&config),
        TurnStopReason::decl(&config),
        PermissionMode::decl(&config),
        DriverTurnInput::decl(&config),
        SessionSummary::decl(&config),
        SessionListParams::decl(&config),
        SessionListResult::decl(&config),
        SessionCreateParams::decl(&config),
        SessionSendTurnParams::decl(&config),
        SessionSendTurnResult::decl(&config),
        SessionSteerParams::decl(&config),
        SessionSteerDelivery::decl(&config),
        SessionSteerResult::decl(&config),
        SessionCancelTurnParams::decl(&config),
        SessionCancelTurnResult::decl(&config),
        SessionStopParams::decl(&config),
        SessionStopResult::decl(&config),
        SessionRestartParams::decl(&config),
        SessionRestartResult::decl(&config),
        NormalizedAgentEvent::decl(&config),
        PersistedSessionEvent::decl(&config),
        SessionEventsParams::decl(&config),
        SessionEventsResult::decl(&config),
        SessionSearchParams::decl(&config),
        SessionSearchHit::decl(&config),
        SessionSearchResult::decl(&config),
        PtyInfo::decl(&config),
        PtyCreateParams::decl(&config),
        PtyListParams::decl(&config),
        PtyListResult::decl(&config),
        PtyResizeParams::decl(&config),
        PtyResizeResult::decl(&config),
        PtyKillParams::decl(&config),
        PtyKillResult::decl(&config),
        PtyWsClientControl::decl(&config),
        PtyWsServerControl::decl(&config),
        HarnessScope::decl(&config),
        HarnessSummary::decl(&config),
        HarnessConfig::decl(&config),
        RolePromptOverride::decl(&config),
        PromptAxisConfig::decl(&config),
        PromptSectionKind::decl(&config),
        PromptSectionPreview::decl(&config),
        CompactionStrategy::decl(&config),
        ContextAxisConfig::decl(&config),
        ScratchFileRef::decl(&config),
        CompactionTriggerKind::decl(&config),
        SessionCompactionRecord::decl(&config),
        BuiltinToolKind::decl(&config),
        McpTransportConfig::decl(&config),
        McpServerConfig::decl(&config),
        RoleToolsOverride::decl(&config),
        ToolsAxisConfig::decl(&config),
        PolicyTargetKind::decl(&config),
        PolicyDecision::decl(&config),
        BudgetPolicyConfig::decl(&config),
        PolicyRule::decl(&config),
        PolicyAxisConfig::decl(&config),
        HookEventKind::decl(&config),
        HookSpec::decl(&config),
        HooksAxisConfig::decl(&config),
        ReasoningEffort::decl(&config),
        ModelRouteSpec::decl(&config),
        ModelsAxisConfig::decl(&config),
        ProviderAdapterKind::decl(&config),
        ProviderAuthScheme::decl(&config),
        ProviderModelPreset::decl(&config),
        ProviderPresetDescriptor::decl(&config),
        WorkflowStageKind::decl(&config),
        StageWorktreePolicy::decl(&config),
        StageLeaseRequirement::decl(&config),
        WorkflowStageSpec::decl(&config),
        WorkflowAxisConfig::decl(&config),
        WorkflowRunStatus::decl(&config),
        WorkflowStageRunStatus::decl(&config),
        WorkflowStageRunSummary::decl(&config),
        WorkflowRunDetail::decl(&config),
        HarnessListParams::decl(&config),
        HarnessListResult::decl(&config),
        HarnessGetParams::decl(&config),
        HarnessGetResult::decl(&config),
        HarnessSaveSource::decl(&config),
        HarnessSaveParams::decl(&config),
        HarnessSaveResult::decl(&config),
        HarnessDeleteParams::decl(&config),
        HarnessDeleteResult::decl(&config),
        HarnessInspectPromptParams::decl(&config),
        HarnessInspectPromptResult::decl(&config),
        ProviderKeyStatus::decl(&config),
        SecretSetProviderKeyParams::decl(&config),
        SecretSetProviderKeyResult::decl(&config),
        SecretListProviderKeysParams::decl(&config),
        SecretListProviderKeysResult::decl(&config),
        SecretDeleteProviderKeyParams::decl(&config),
        SecretDeleteProviderKeyResult::decl(&config),
        WorkflowRunParams::decl(&config),
        WorkflowRunResult::decl(&config),
        WorkflowStatusParams::decl(&config),
        WorkflowStatusResult::decl(&config),
        WorkflowListParams::decl(&config),
        WorkflowListResult::decl(&config),
        WorkflowCancelParams::decl(&config),
        WorkflowCancelResult::decl(&config),
        SessionCompactParams::decl(&config),
        SessionCompactResult::decl(&config),
        SessionCompactionsParams::decl(&config),
        SessionCompactionsResult::decl(&config),
        LeaseKey::decl(&config),
        LeaseState::decl(&config),
        LeaseConflictPolicy::decl(&config),
        LeaseRecord::decl(&config),
        LeaseQueueSnapshot::decl(&config),
        WorkflowLeaseBadge::decl(&config),
        RemoteTransportKind::decl(&config),
        RemoteAuthConfig::decl(&config),
        HostKeyPolicy::decl(&config),
        RemoteTargetRecord::decl(&config),
        RemoteAuditAction::decl(&config),
        RemoteAuditOutcome::decl(&config),
        RemoteAuditLog::decl(&config),
        CloudPresetProfile::decl(&config),
        CloudPresetDescriptor::decl(&config),
        SftpEntryKind::decl(&config),
        SftpEntry::decl(&config),
        DbEngineKind::decl(&config),
        DbTunnelConfig::decl(&config),
        DbProfileRecord::decl(&config),
        WriteGateReason::decl(&config),
        SqlClassification::decl(&config),
        DbColumnInfo::decl(&config),
        DbForeignKeyInfo::decl(&config),
        DbIndexInfo::decl(&config),
        DbTableSchema::decl(&config),
        DbSchemaSnapshot::decl(&config),
        DbQueryOutcome::decl(&config),
        RemotePresetListParams::decl(&config),
        CloudPresetListResult::decl(&config),
        RemoteTargetListParams::decl(&config),
        RemoteTargetListResult::decl(&config),
        RemoteTargetCreateParams::decl(&config),
        RemoteTargetUpdateParams::decl(&config),
        RemoteTargetDeleteParams::decl(&config),
        RemoteTargetDeleteResult::decl(&config),
        RemoteTargetTestParams::decl(&config),
        RemoteTargetTestResult::decl(&config),
        RemoteExecParams::decl(&config),
        RemoteExecResult::decl(&config),
        RemoteAuditListParams::decl(&config),
        RemoteAuditListResult::decl(&config),
        LeaseAcquireParams::decl(&config),
        LeaseAcquireResult::decl(&config),
        LeaseHeartbeatParams::decl(&config),
        LeaseReleaseParams::decl(&config),
        LeaseRevokeParams::decl(&config),
        LeaseRevokeResult::decl(&config),
        LeaseListParams::decl(&config),
        LeaseListResult::decl(&config),
        LeaseQueueParams::decl(&config),
        SftpListDirParams::decl(&config),
        SftpListDirResult::decl(&config),
        SftpStatParams::decl(&config),
        SftpReadFileParams::decl(&config),
        SftpReadFileResult::decl(&config),
        SftpWriteFileParams::decl(&config),
        SftpWriteFileResult::decl(&config),
        SftpMkdirParams::decl(&config),
        SftpRemoveParams::decl(&config),
        SftpRenameParams::decl(&config),
        SftpMutationResult::decl(&config),
        DbProfileListParams::decl(&config),
        DbProfileListResult::decl(&config),
        DbProfileCreateParams::decl(&config),
        DbProfileDeleteParams::decl(&config),
        DbProfileDeleteResult::decl(&config),
        DbInspectSchemaParams::decl(&config),
        DbClassifySqlParams::decl(&config),
        DbQueryParams::decl(&config),
        RemoteAuthMode::decl(&config),
        PasskeyDeviceRecord::decl(&config),
        RemoteAccessStatusResult::decl(&config),
        RemotePairingStartParams::decl(&config),
        RemotePairingStartResult::decl(&config),
        RemoteDeviceListResult::decl(&config),
        RemoteDeviceRevokeParams::decl(&config),
        RemoteDeviceRevokeResult::decl(&config),
        PushVapidPublicKeyResult::decl(&config),
        PushSubscribeParams::decl(&config),
        PushSubscriptionRecord::decl(&config),
        PushSubscriptionSummary::decl(&config),
        PushUnsubscribeParams::decl(&config),
        PushUnsubscribeResult::decl(&config),
        PushSubscriptionListResult::decl(&config),
        PushTestParams::decl(&config),
        PushTestResult::decl(&config),
        WebhookKind::decl(&config),
        PushWebhookRecord::decl(&config),
        PushWebhookListResult::decl(&config),
        PushWebhookUpsertParams::decl(&config),
        PushWebhookDeleteParams::decl(&config),
        PushWebhookDeleteResult::decl(&config),
        ImportSourceKind::decl(&config),
        ImportContinuationMode::decl(&config),
        ImportDiscoverParams::decl(&config),
        ImportCandidateSummary::decl(&config),
        ImportDiscoverResult::decl(&config),
        ImportPreviewParams::decl(&config),
        ImportMessagePreview::decl(&config),
        ImportPreviewResult::decl(&config),
        ImportExecuteParams::decl(&config),
        ImportedSessionRecord::decl(&config),
        ImportExecuteResult::decl(&config),
        SessionForkParams::decl(&config),
        RemoteAuthStatusResponse::decl(&config),
        PairingRedeemRequest::decl(&config),
        PairingRedeemResponse::decl(&config),
        WebAuthnRegisterStartRequest::decl(&config),
        WebAuthnRegisterStartResponse::decl(&config),
        WebAuthnRegisterFinishRequest::decl(&config),
        WebAuthnRegisterFinishResponse::decl(&config),
        WebAuthnLoginStartResponse::decl(&config),
        WebAuthnLoginFinishRequest::decl(&config),
        WebAuthnLoginFinishResponse::decl(&config),
        RemoteAuthLogoutResponse::decl(&config),
        DaemonEvent::decl(&config),
        WsServerEnvelope::decl(&config),
        NexumBootstrapConfig::decl(&config),
        DaemonRuntimeInfo::decl(&config),
        SystemResourcesSnapshotParams::decl(&config),
        SystemResourceSummary::decl(&config),
        DaemonResourceSummary::decl(&config),
        ProcessResourceEntry::decl(&config),
        SessionResourceGroup::decl(&config),
        PtyResourceGroup::decl(&config),
        SystemResourcesSnapshotResult::decl(&config),
        SystemProcessTerminateParams::decl(&config),
        SystemProcessTerminateResult::decl(&config),
        GlossaryScope::decl(&config),
        GlossaryEntrySource::decl(&config),
        GlossaryCategoryKind::decl(&config),
        GlossaryExtraSense::decl(&config),
        GlossaryEntryRecord::decl(&config),
        GlossaryListParams::decl(&config),
        GlossaryListResult::decl(&config),
        GlossaryUpsertParams::decl(&config),
        GlossaryUpsertResult::decl(&config),
        GlossaryDeleteParams::decl(&config),
        GlossaryDeleteResult::decl(&config),
        GlossarySettings::decl(&config),
        GlossarySettingsUpdateParams::decl(&config),
        GlossaryLanguage::decl(&config),
        GlossaryExplainParams::decl(&config),
        GlossaryExplainResult::decl(&config),
        GlossaryScopeTarget::decl(&config),
        GlossaryConflictPolicy::decl(&config),
        GlossaryImportScopeParams::decl(&config),
        GlossaryImportScopeResult::decl(&config),
        FsBrowseEntryKind::decl(&config),
        FsQuickRootKind::decl(&config),
        FsQuickRoot::decl(&config),
        FsBrowseEntry::decl(&config),
        FsBrowseLocalParams::decl(&config),
        FsBrowseLocalResult::decl(&config),
        FsPreviewImageParams::decl(&config),
        FsPreviewImageResult::decl(&config),
        FsFileContentKind::decl(&config),
        FsReadFileParams::decl(&config),
        FsReadFileResult::decl(&config),
        FsListDirParams::decl(&config),
        FsListDirEntry::decl(&config),
        FsListDirResult::decl(&config),
        ProjectRecord::decl(&config),
        ProjectListResult::decl(&config),
        ProjectCreateParams::decl(&config),
        ProjectUpdateParams::decl(&config),
        ProjectDeleteParams::decl(&config),
        ProjectDeleteResult::decl(&config),
        ProjectReorderParams::decl(&config),
        ProjectReorderResult::decl(&config),
        WorkspaceUpdateParams::decl(&config),
        WorkspaceReorderParams::decl(&config),
        WorkspaceReorderResult::decl(&config),
        WorkspaceSearchFilesParams::decl(&config),
        WorkspaceFileCandidate::decl(&config),
        WorkspaceSearchFilesResult::decl(&config),
        WorkspaceListSkillsParams::decl(&config),
        WorkspaceSkillItem::decl(&config),
        WorkspaceListSkillsResult::decl(&config),
        SessionUpdateParams::decl(&config),
        SessionDeleteParams::decl(&config),
        SessionDeleteResult::decl(&config),
        SessionSetCompletedParams::decl(&config),
        SessionSetCompletedResult::decl(&config),
        SessionReorderScope::decl(&config),
        SessionReorderParams::decl(&config),
        SessionOrderEntry::decl(&config),
        SessionReorderResult::decl(&config),
        PtyDeleteParams::decl(&config),
        PtyDeleteResult::decl(&config),
        PromptAttachmentKind::decl(&config),
        SessionStageAttachmentParams::decl(&config),
        StagedAttachment::decl(&config),
        PromptAttachmentInput::decl(&config),
        GithubIssueStateFilter::decl(&config),
        GithubSummaryParams::decl(&config),
        GithubAvailabilityStatus::decl(&config),
        GithubLabelChip::decl(&config),
        GithubIssueItem::decl(&config),
        GithubMilestoneItem::decl(&config),
        GithubSummaryResult::decl(&config),
        UsagePeriod::decl(&config),
        UsageSummaryParams::decl(&config),
        UsageMetricsBucket::decl(&config),
        UsagePeriodSummary::decl(&config),
        BudgetGaugeItem::decl(&config),
        SessionBudgetGauge::decl(&config),
        SessionUsageBreakdown::decl(&config),
        QuotaNoteKind::decl(&config),
        ProviderQuotaNote::decl(&config),
        UsageWindowTotals::decl(&config),
        UsageProviderBreakdown::decl(&config),
        UsageModelBreakdown::decl(&config),
        UsageDailyProviderCell::decl(&config),
        UsageDailyPoint::decl(&config),
        QuotaWindowMeasureKind::decl(&config),
        QuotaWindowSourceKind::decl(&config),
        UsageQuotaWindow::decl(&config),
        UsageSummaryResult::decl(&config),
        PeerGroupRole::decl(&config),
        PeerMemberStatus::decl(&config),
        LocalPeerInfo::decl(&config),
        PeerGroupRecord::decl(&config),
        PeerMemberSummary::decl(&config),
        PeerWorkspaceRecord::decl(&config),
        PeerSessionRecord::decl(&config),
        PeerAttentionRecord::decl(&config),
        PeerGroupStatusResult::decl(&config),
        PeerGroupCreateParams::decl(&config),
        PeerGroupUpdateSettingsParams::decl(&config),
        PeerGroupCreateInviteParams::decl(&config),
        PeerGroupCreateInviteResult::decl(&config),
        PeerGroupJoinParams::decl(&config),
        PeerGroupRevokeMemberParams::decl(&config),
        PeerGroupLeaveResult::decl(&config),
        ProviderConnectionKind::decl(&config),
        ProviderModelsSource::decl(&config),
        ProviderAuthStatus::decl(&config),
        ProviderConnectionConfig::decl(&config),
        ProviderModelDescriptor::decl(&config),
        ProviderConnectionView::decl(&config),
        ProviderConnectionsListResult::decl(&config),
        ProviderConnectionsRefreshParams::decl(&config),
        ProviderConnectionUpdateParams::decl(&config),
        ProviderConnectionTestParams::decl(&config),
        ProviderConnectionTestResult::decl(&config),
        ProviderCliUpdateParams::decl(&config),
        ProviderCliUpdateResult::decl(&config),
    ];

    let mut out = String::new();
    out.push_str("// @generated by `cargo run -p nexum-contracts --bin export-types`\n");
    out.push_str("// 手編集禁止: 変更は `crates/nexum-contracts` で行い再生成してください。\n\n");
    out.push_str(
        "export type JsonValue =\n  | null\n  | boolean\n  | number\n  | string\n  | JsonValue[]\n  | { [key: string]: JsonValue };\n\n",
    );

    for decl in decls {
        let normalized = decl.replace("\r\n", "\n");
        let trimmed = normalized.trim();
        if !trimmed.starts_with("export ") {
            out.push_str("export ");
        }
        out.push_str(trimmed);
        out.push_str("\n\n");
    }

    out.trim_end().to_owned() + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ターンの推論強度は旧形式で省略され指定時に往復する() {
        let old = serde_json::json!({"turn_id": "t", "prompt": "test"});
        let mut input: DriverTurnInput = serde_json::from_value(old).unwrap();
        assert_eq!(input.reasoning_effort, None);
        assert!(
            serde_json::to_value(&input)
                .unwrap()
                .get("reasoning_effort")
                .is_none()
        );

        input.reasoning_effort = Some("high".into());
        let json = serde_json::to_value(&input).unwrap();
        assert_eq!(json["reasoning_effort"], "high");
        assert_eq!(
            serde_json::from_value::<DriverTurnInput>(json).unwrap(),
            input
        );
    }

    #[test]
    fn エラーコードがスネークケースでシリアライズされる() {
        let json = serde_json::to_string(&ErrorCode::MethodNotFound).expect("serialize");
        assert_eq!(json, "\"method_not_found\"");
        let path_denied = serde_json::to_string(&ErrorCode::PathDenied).expect("serialize");
        assert_eq!(path_denied, "\"path_denied\"");
        let unsupported = serde_json::to_string(&ErrorCode::UnsupportedTarget).expect("serialize");
        assert_eq!(unsupported, "\"unsupported_target\"");
    }

    #[test]
    fn 実行ターゲットとリーストークンがタグ付きでラウンドトリップする() {
        let target = ExecutionTarget::SshLease {
            target_id: "srv-1".to_owned(),
            os_user: "deploy".to_owned(),
            working_dir: "/srv/app".to_owned(),
            lease: LeaseToken {
                lease_id: "lease_01".to_owned(),
                lease_epoch: 7,
            },
        };
        let value = serde_json::to_value(&target).expect("serialize");
        assert_eq!(value["kind"], "ssh_lease");
        assert_eq!(value["lease"]["lease_epoch"], 7);
        let decoded: ExecutionTarget = serde_json::from_value(value).expect("deserialize");
        assert_eq!(decoded, target);
    }

    #[test]
    fn 正規化エージェントイベントがkindタグ付きでシリアライズされる() {
        let ev = NormalizedAgentEvent::TurnFinished {
            turn_id: "turn_1".to_owned(),
            stop_reason: TurnStopReason::Completed,
        };
        assert_eq!(ev.kind_name(), "turn_finished");
        assert_eq!(ev.turn_id(), Some("turn_1"));
        let value = serde_json::to_value(&ev).expect("serialize");
        assert_eq!(value["kind"], "turn_finished");
        assert_eq!(value["stop_reason"], "completed");
    }

    #[test]
    fn デーモンイベントがタグ付きでシリアライズされる() {
        let event = DaemonEvent::Connected {
            server_version: "0.2".to_owned(),
            current_seq_id: 1,
        };
        let value = serde_json::to_value(&event).expect("serialize");
        assert_eq!(value["type"], "connected");
        assert_eq!(value["server_version"], "0.2");
        assert_eq!(value["current_seq_id"], 1);

        let replay = DaemonEvent::ReplayCompleted {
            replayed_count: 3,
            up_to_seq_id: 10,
        };
        let replay_val = serde_json::to_value(&replay).expect("serialize");
        assert_eq!(replay_val["type"], "replay_completed");
        assert_eq!(replay_val["replayed_count"], 3);
        assert_eq!(replay_val["up_to_seq_id"], 10);
    }

    #[test]
    fn ts定義生成が決定論的かつlf改行のみである() {
        let first = render_typescript_definitions();
        let second = render_typescript_definitions();
        assert_eq!(first, second);
        assert!(!first.contains('\r'));
        assert!(first.contains("export type ErrorCode ="));
        assert!(first.contains("export type ExecutionTarget ="));
        assert!(first.contains("export type NormalizedAgentEvent ="));
        assert!(first.contains("export type PtyWsClientControl ="));
        assert!(first.contains("export type DaemonRuntimeInfo ="));
        assert!(first.contains("export type AttentionDecision ="));
        assert!(first.contains("export type AttentionItem ="));
        assert!(first.contains("export type WorkflowNode ="));
        assert!(first.contains("export type CanvasLayout ="));
        assert!(first.contains("export type WorktreeDiffResult ="));
        assert!(first.contains("export type HarnessConfig ="));
        assert!(first.contains("export type WorkflowRunDetail ="));
        assert!(first.contains("export type ProviderKeyStatus ="));
        assert!(first.contains("export type SessionCompactionRecord ="));
        assert!(first.contains("export type LeaseRecord ="));
        assert!(first.contains("export type RemoteTargetRecord ="));
        assert!(first.contains("export type SftpEntry ="));
        assert!(first.contains("export type DbQueryOutcome ="));
        assert!(first.contains("export type WorkflowLeaseBadge ="));
        assert!(first.contains("export type PasskeyDeviceRecord ="));
        assert!(first.contains("export type PushSubscriptionSummary ="));
        assert!(first.contains("export type PushWebhookRecord ="));
        assert!(first.contains("export type ImportCandidateSummary ="));
        assert!(first.contains("export type ImportedSessionRecord ="));
        assert!(first.contains("export type SessionForkParams ="));
        assert!(first.contains("export type RemoteAuthStatusResponse ="));
        assert!(
            !first.contains("bigint"),
            "generated TypeScript must not contain bigint"
        );
        assert!(
            !first.contains("Record<symbol, never>"),
            "generated TypeScript must not contain Record<symbol, never>"
        );
    }

    #[test]
    fn m3エラーコードとrpcメソッド定数が正しく定義されている() {
        let codes = [
            (
                ErrorCode::SecretStoreUnavailable,
                "\"secret_store_unavailable\"",
            ),
            (ErrorCode::SecretNotConfigured, "\"secret_not_configured\""),
            (
                ErrorCode::AuthBoundaryViolation,
                "\"auth_boundary_violation\"",
            ),
            (
                ErrorCode::InvalidHarnessConfig,
                "\"invalid_harness_config\"",
            ),
            (ErrorCode::InvalidWorkflowDag, "\"invalid_workflow_dag\""),
            (ErrorCode::HookExecutionFailed, "\"hook_execution_failed\""),
        ];
        for (code, expected) in codes {
            assert_eq!(serde_json::to_string(&code).expect("serialize"), expected);
        }

        assert_eq!(rpc_methods::HARNESS_LIST, "harness.list");
        assert_eq!(rpc_methods::HARNESS_GET, "harness.get");
        assert_eq!(rpc_methods::HARNESS_SAVE, "harness.save");
        assert_eq!(rpc_methods::HARNESS_DELETE, "harness.delete");
        assert_eq!(
            rpc_methods::HARNESS_INSPECT_PROMPT,
            "harness.inspect_prompt"
        );
        assert_eq!(
            rpc_methods::SECRET_SET_PROVIDER_KEY,
            "secret.set_provider_key"
        );
        assert_eq!(
            rpc_methods::SECRET_LIST_PROVIDER_KEYS,
            "secret.list_provider_keys"
        );
        assert_eq!(
            rpc_methods::SECRET_DELETE_PROVIDER_KEY,
            "secret.delete_provider_key"
        );
        assert_eq!(rpc_methods::WORKFLOW_RUN, "workflow.run");
        assert_eq!(rpc_methods::WORKFLOW_STATUS, "workflow.status");
        assert_eq!(rpc_methods::WORKFLOW_LIST, "workflow.list");
        assert_eq!(rpc_methods::WORKFLOW_CANCEL, "workflow.cancel");
        assert_eq!(rpc_methods::SESSION_COMPACT, "session.compact");
        assert_eq!(rpc_methods::SESSION_COMPACTIONS, "session.compactions");
    }

    #[test]
    fn secret_set_provider_key_paramsのdebug出力にapiキーが漏れない() {
        let secret = "sk-test-canary-secret-12345";
        let params = SecretSetProviderKeyParams {
            provider_id: "openai".to_owned(),
            api_key: secret.to_owned(),
        };
        let debug_out = format!("{params:?}");
        assert!(!debug_out.contains(secret));
        assert!(debug_out.contains("openai"));
        assert!(debug_out.contains("[redacted]"));
    }

    #[test]
    fn 七軸harness_configがtomlとjsonでラウンドトリップする() {
        let raw_toml = r#"
schema_version = 1
name = "default"
display_name = "Default Built-in Harness"
description = "7軸カスタマイズ対応の標準内蔵ハーネス"

[prompt]
base_prompt_file = "prompts/base.md"
autoload_agents_md = true
workspace_rules_files = [".nexum/rules.md"]
include_environment_facts = true

[prompt.roles.architect]
system_append = "設計に専念すること。"

[context]
max_tool_output_bytes = 32768
max_tool_output_lines = 400
scratch_offload_enabled = true
auto_compact_threshold_tokens = 80000
strategy = "structured_summary"
keep_recent_turns = 6
summary_prompt_file = "prompts/compaction.md"
pinned_files = ["AGENTS.md"]

[tools]
builtin = ["fs_read", "fs_edit", "fs_list", "code_search", "shell_exec", "ask_user", "subagent_spawn"]
mcp_allow = ["*"]
mcp_deny = []

[[tools.mcp_servers]]
id = "local_tools"
enabled = false
transport = { kind = "stdio", command = "mcp-server", args = [], env = {} }
startup_timeout_ms = 10000
call_timeout_ms = 30000

[tools.roles.architect]
builtin = ["fs_read", "fs_list", "code_search", "ask_user"]
mcp_allow = ["mcp:local_tools:read_*"]
mcp_deny = ["mcp:*:write_*"]

[policy]
default_decision = "ask"

[policy.budget]
max_turns = 30
max_input_tokens = 500000
max_cost_usd = 5.0

[[policy.rules]]
tool = "shell_exec"
target_kind = "local"
command_regex = "^cargo\\s+test"
decision = "allow"

[hooks]
max_stop_check_retries = 3

[models]
primary = { provider_id = "openai", model_id = "gpt-4.1", reasoning_effort = "medium" }
compactor = { provider_id = "openai", model_id = "gpt-4.1-mini", reasoning_effort = "low" }

[models.roles.architect]
provider_id = "anthropic"
model_id = "claude-sonnet-4-5"
reasoning_effort = "high"

[workflow]
id = "standard_pipeline"
display_name = "Standard Pipeline"
fail_fast = true

[[workflow.stages]]
id = "design"
display_name = "Design"
kind = "agent"
driver_id = "nexum-harness"
harness_name = "default"
role = "architect"
depends_on = []
worktree = { mode = "shared" }
prompt_template = "{{workflow_goal}}"

[[workflow.stages]]
id = "gate"
display_name = "Gate"
kind = "human_gate"
depends_on = ["design"]
gate_prompt = "承認しますか？"

[[workflow.stages]]
id = "impl"
display_name = "Impl"
kind = "agent"
driver_id = "acp:codex"
depends_on = ["gate"]
worktree = { mode = "isolated", branch_prefix = "wf" }
"#;

        let parsed: HarnessConfig = toml::from_str(raw_toml).expect("parse harness toml");
        assert_eq!(parsed.name, "default");
        assert_eq!(
            parsed.context.strategy,
            CompactionStrategy::StructuredSummary
        );
        assert_eq!(parsed.tools.mcp_servers.len(), 1);
        assert_eq!(parsed.policy.rules.len(), 1);
        assert_eq!(parsed.workflow.as_ref().unwrap().stages.len(), 3);

        let json_val = serde_json::to_value(&parsed).expect("to json");
        let from_json: HarnessConfig = serde_json::from_value(json_val).expect("from json");
        assert_eq!(from_json, parsed);

        let re_toml = toml::to_string_pretty(&from_json).expect("to toml");
        let reparsed: HarnessConfig = toml::from_str(&re_toml).expect("reparse toml");
        assert_eq!(reparsed, parsed);
    }

    #[test]
    fn harness_configの全フックとstreamable_httpとleaseとmcp_allow区別がラウンドトリップする() {
        let raw_toml = r#"
schema_version = 1
name = "full-coverage"
display_name = "Full Coverage Harness"
description = "HookSpec 6種 / StreamableHttp / Isolated(None) / StageLeaseRequirement / RoleToolsOverride"

[tools]
builtin = ["fs_read"]
mcp_allow = ["*"]
mcp_deny = []

[[tools.mcp_servers]]
id = "remote_docs"
enabled = true
transport = { kind = "streamable_http", url = "https://example.invalid/mcp", headers = { Authorization = "Bearer placeholder" } }
startup_timeout_ms = 5000
call_timeout_ms = 15000

[tools.roles.inherit_mcp]
builtin = ["fs_read"]

[tools.roles.deny_all_mcp]
builtin = ["fs_read"]
mcp_allow = []
mcp_deny = []

[hooks]
max_stop_check_retries = 2

[hooks.on_session_start]
executable = "nexum-hook"
args = ["start"]
timeout_ms = 5000
max_output_bytes = 4096
fail_closed = true

[hooks.pre_model_call]
executable = "nexum-hook"
args = ["pre-model"]
timeout_ms = 5000
max_output_bytes = 4096
fail_closed = false

[hooks.pre_tool_use]
executable = "nexum-hook"
args = ["pre-tool"]
timeout_ms = 5000
max_output_bytes = 4096
fail_closed = true

[hooks.post_tool_use]
executable = "nexum-hook"
args = ["post-tool"]
timeout_ms = 5000
max_output_bytes = 4096
fail_closed = false

[hooks.pre_compact]
executable = "nexum-hook"
args = ["pre-compact"]
timeout_ms = 10000
max_output_bytes = 8192
fail_closed = true

[hooks.on_stop_check]
executable = "nexum-hook"
args = ["stop-check"]
timeout_ms = 15000
max_output_bytes = 16384
fail_closed = true

[models]
primary = { provider_id = "openai", model_id = "gpt-4.1" }

[workflow]
id = "remote_pipeline"
display_name = "Remote Pipeline"
fail_fast = true

[[workflow.stages]]
id = "isolated_no_prefix"
display_name = "Isolated Without Prefix"
kind = "agent"
driver_id = "nexum-harness"
worktree = { mode = "isolated" }
lease = { target_id = "dev-host", os_user = "worker", scope = "repo-build" }
"#;

        let parsed: HarnessConfig = toml::from_str(raw_toml).expect("parse full harness toml");

        // 全 6 フックの存在と設定値
        assert!(parsed.hooks.on_session_start.is_some());
        assert!(parsed.hooks.pre_model_call.is_some());
        assert!(parsed.hooks.pre_tool_use.is_some());
        assert!(parsed.hooks.post_tool_use.is_some());
        assert!(parsed.hooks.pre_compact.is_some());
        assert!(parsed.hooks.on_stop_check.is_some());

        // StreamableHttp
        assert!(matches!(
            &parsed.tools.mcp_servers[0].transport,
            McpTransportConfig::StreamableHttp { url, headers }
                if url == "https://example.invalid/mcp"
                    && headers.get("Authorization").map(String::as_str) == Some("Bearer placeholder")
        ));

        // RoleToolsOverride: 未指定(継承) vs Some(vec![])(全拒否)
        assert_eq!(parsed.tools.roles["inherit_mcp"].mcp_allow, None);
        assert_eq!(parsed.tools.roles["deny_all_mcp"].mcp_allow, Some(vec![]));

        // StageWorktreePolicy::Isolated { branch_prefix: None } & StageLeaseRequirement
        let stage = &parsed.workflow.as_ref().unwrap().stages[0];
        assert_eq!(
            stage.worktree,
            StageWorktreePolicy::Isolated {
                branch_prefix: None
            }
        );
        assert_eq!(
            stage.lease,
            Some(StageLeaseRequirement {
                target_id: "dev-host".to_owned(),
                os_user: "worker".to_owned(),
                scope: Some("repo-build".to_owned()),
            })
        );

        // JSON 往復
        let json_val = serde_json::to_value(&parsed).expect("to json");
        assert!(json_val["tools"]["roles"]["inherit_mcp"]["mcp_allow"].is_null());
        assert_eq!(
            json_val["tools"]["roles"]["deny_all_mcp"]["mcp_allow"],
            serde_json::json!([])
        );
        let from_json: HarnessConfig = serde_json::from_value(json_val).expect("from json");
        assert_eq!(from_json, parsed);

        // TOML 往復
        let re_toml = toml::to_string_pretty(&from_json).expect("to toml");
        let reparsed: HarnessConfig = toml::from_str(&re_toml).expect("reparse toml");
        assert_eq!(reparsed, parsed);
        assert_eq!(reparsed.tools.roles["inherit_mcp"].mcp_allow, None);
        assert_eq!(reparsed.tools.roles["deny_all_mcp"].mcp_allow, Some(vec![]));
    }

    #[test]
    fn m3デーモンイベント4バリアントがタグ付きでシリアライズされる() {
        let updated = DaemonEvent::HarnessUpdated {
            workspace_id: "ws_1".to_owned(),
            summary: Box::new(HarnessSummary {
                name: "default".to_owned(),
                display_name: "Default".to_owned(),
                description: "desc".to_owned(),
                scope: HarnessScope::Workspace,
                has_workflow: true,
                roles: vec!["architect".to_owned()],
                file_path: Some(".nexum/harnesses/default.toml".to_owned()),
                updated_at_ms: Some(1_700_000_000_000),
            }),
        };
        assert_eq!(
            serde_json::to_value(&updated).unwrap()["type"],
            "harness_updated"
        );

        let deleted = DaemonEvent::HarnessDeleted {
            workspace_id: "ws_1".to_owned(),
            name: "custom".to_owned(),
        };
        assert_eq!(
            serde_json::to_value(&deleted).unwrap()["type"],
            "harness_deleted"
        );

        let key_updated = DaemonEvent::ProviderKeyUpdated {
            status: ProviderKeyStatus {
                provider_id: "openai".to_owned(),
                display_name: "OpenAI".to_owned(),
                auth_scheme: ProviderAuthScheme::KeyringApiKey,
                configured: true,
                updated_at_ms: Some(1_700_000_000_000),
            },
        };
        assert_eq!(
            serde_json::to_value(&key_updated).unwrap()["type"],
            "provider_key_updated"
        );

        let wf_updated = DaemonEvent::WorkflowRunUpdated {
            run: Box::new(WorkflowRunDetail {
                workflow_run_id: "wfr_1".to_owned(),
                workspace_id: "ws_1".to_owned(),
                harness_name: "default".to_owned(),
                workflow_id: "standard_pipeline".to_owned(),
                display_name: "Standard Pipeline".to_owned(),
                goal_prompt: "goal".to_owned(),
                status: WorkflowRunStatus::Running,
                last_error: None,
                stages: Vec::new(),
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_000_000,
                finished_at_ms: None,
            }),
        };
        assert_eq!(
            serde_json::to_value(&wf_updated).unwrap()["type"],
            "workflow_run_updated"
        );
    }

    #[test]
    fn secret_responseのdebug出力と解決要約に平文が漏れない() {
        let secret = "SUPER_SECRET_TOKEN_XYZ";
        let decision = AttentionDecision::SecretResponse {
            value: secret.to_owned(),
        };

        let debug_out = format!("{decision:?}");
        assert!(!debug_out.contains(secret));
        assert!(debug_out.contains("[redacted]"));

        let summary_secret_input = decision.to_safe_resolution_summary(AttentionKind::SecretInput);
        assert_eq!(summary_secret_input, "[redacted]");
        assert!(!summary_secret_input.contains(secret));

        let summary_tool_approval =
            decision.to_safe_resolution_summary(AttentionKind::ToolApproval);
        assert_eq!(summary_tool_approval, "[redacted]");
        assert!(!summary_tool_approval.contains(secret));
    }

    #[test]
    fn secret_inputに対する各決定の解決要約が安全にマスクされる() {
        let text_decision = AttentionDecision::TextResponse {
            text: "ANOTHER_SECRET_VALUE".to_owned(),
        };
        assert_eq!(
            text_decision.to_safe_resolution_summary(AttentionKind::SecretInput),
            "[redacted]"
        );
        assert_eq!(
            AttentionDecision::Approve.to_safe_resolution_summary(AttentionKind::SecretInput),
            "[redacted]"
        );
        assert_eq!(
            AttentionDecision::Deny {
                reason: Some("sensitive reason".to_owned()),
            }
            .to_safe_resolution_summary(AttentionKind::SecretInput),
            "denied"
        );
        assert_eq!(
            AttentionDecision::Deny { reason: None }
                .to_safe_resolution_summary(AttentionKind::SecretInput),
            "denied"
        );
    }

    #[test]
    fn attention_decisionの通常解決要約が正しく生成される() {
        assert_eq!(
            AttentionDecision::Approve.to_safe_resolution_summary(AttentionKind::ToolApproval),
            "approved"
        );
        assert_eq!(
            AttentionDecision::ApproveAlways
                .to_safe_resolution_summary(AttentionKind::ToolApproval),
            "approved_always"
        );
        assert_eq!(
            AttentionDecision::Deny {
                reason: Some("  not safe  ".to_owned()),
            }
            .to_safe_resolution_summary(AttentionKind::ToolApproval),
            "denied: not safe"
        );
        assert_eq!(
            AttentionDecision::Deny {
                reason: Some("   ".to_owned()),
            }
            .to_safe_resolution_summary(AttentionKind::ToolApproval),
            "denied"
        );
        assert_eq!(
            AttentionDecision::SelectOption {
                option_id: "opt_a".to_owned(),
            }
            .to_safe_resolution_summary(AttentionKind::ClarificationQuestion),
            "selected:opt_a"
        );
        let long_text = "a".repeat(125);
        let summary = AttentionDecision::TextResponse { text: long_text }
            .to_safe_resolution_summary(AttentionKind::ClarificationQuestion);
        assert_eq!(summary.chars().count(), 121);
        assert!(summary.ends_with('\u{2026}'));
    }

    #[test]
    fn m1形式のattention_requiredイベントが後方互換でデシリアライズされる() {
        let legacy_json = r#"{
            "kind": "attention_required",
            "turn_id": "turn_42",
            "attention_id": "att_1",
            "reason": "approval needed"
        }"#;
        let parsed: NormalizedAgentEvent =
            serde_json::from_str(legacy_json).expect("deserialize legacy attention_required");
        match parsed {
            NormalizedAgentEvent::AttentionRequired {
                turn_id,
                attention_id,
                reason,
                kind,
                title,
                description,
                payload_json,
                options,
            } => {
                assert_eq!(turn_id, "turn_42");
                assert_eq!(attention_id, "att_1");
                assert_eq!(reason, "approval needed");
                assert_eq!(kind, None);
                assert_eq!(title, None);
                assert_eq!(description, None);
                assert_eq!(payload_json, None);
                assert!(options.is_empty());
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn m4エラーコードとrpcメソッド定数が正しく定義されている() {
        let codes = [
            (
                ErrorCode::LeaseFencingRejected,
                "\"lease_fencing_rejected\"",
            ),
            (
                ErrorCode::LeaseConflictBlocked,
                "\"lease_conflict_blocked\"",
            ),
            (
                ErrorCode::RemoteConnectionFailed,
                "\"remote_connection_failed\"",
            ),
            (ErrorCode::DbOperationFailed, "\"db_operation_failed\""),
        ];
        for (code, expected) in codes {
            assert_eq!(serde_json::to_string(&code).expect("serialize"), expected);
        }

        assert_eq!(rpc_methods::REMOTE_PRESET_LIST, "remote.preset.list");
        assert_eq!(rpc_methods::REMOTE_TARGET_LIST, "remote.target.list");
        assert_eq!(rpc_methods::REMOTE_TARGET_CREATE, "remote.target.create");
        assert_eq!(rpc_methods::REMOTE_TARGET_UPDATE, "remote.target.update");
        assert_eq!(rpc_methods::REMOTE_TARGET_DELETE, "remote.target.delete");
        assert_eq!(rpc_methods::REMOTE_TARGET_TEST, "remote.target.test");
        assert_eq!(rpc_methods::REMOTE_EXEC, "remote.exec");
        assert_eq!(rpc_methods::REMOTE_AUDIT_LIST, "remote.audit.list");
        assert_eq!(rpc_methods::LEASE_ACQUIRE, "lease.acquire");
        assert_eq!(rpc_methods::LEASE_HEARTBEAT, "lease.heartbeat");
        assert_eq!(rpc_methods::LEASE_RELEASE, "lease.release");
        assert_eq!(rpc_methods::LEASE_REVOKE, "lease.revoke");
        assert_eq!(rpc_methods::LEASE_LIST, "lease.list");
        assert_eq!(rpc_methods::LEASE_QUEUE, "lease.queue");
        assert_eq!(rpc_methods::SFTP_LIST_DIR, "sftp.list_dir");
        assert_eq!(rpc_methods::SFTP_STAT, "sftp.stat");
        assert_eq!(rpc_methods::SFTP_READ_FILE, "sftp.read_file");
        assert_eq!(rpc_methods::SFTP_WRITE_FILE, "sftp.write_file");
        assert_eq!(rpc_methods::SFTP_MKDIR, "sftp.mkdir");
        assert_eq!(rpc_methods::SFTP_REMOVE, "sftp.remove");
        assert_eq!(rpc_methods::SFTP_RENAME, "sftp.rename");
        assert_eq!(rpc_methods::DB_PROFILE_LIST, "db.profile.list");
        assert_eq!(rpc_methods::DB_PROFILE_CREATE, "db.profile.create");
        assert_eq!(rpc_methods::DB_PROFILE_DELETE, "db.profile.delete");
        assert_eq!(rpc_methods::DB_INSPECT_SCHEMA, "db.inspect_schema");
        assert_eq!(rpc_methods::DB_CLASSIFY_SQL, "db.classify_sql");
        assert_eq!(rpc_methods::DB_QUERY, "db.query");
    }

    #[test]
    fn m4秘密入力パラメータのdebug出力に平文が漏れない() {
        let passphrase = "secret-ssh-passphrase-canary";
        let private_key = "-----BEGIN OPENSSH PRIVATE KEY-----\ncanary-key-body\n-----END OPENSSH PRIVATE KEY-----";
        let create_remote = RemoteTargetCreateParams {
            workspace_id: Some("ws_1".to_owned()),
            name: "gpu-01".to_owned(),
            transport: RemoteTransportKind::DirectSsh,
            host: "10.0.0.10".to_owned(),
            port: 22,
            default_os_user: "deploy".to_owned(),
            allow_subscopes: false,
            default_conflict_policy: LeaseConflictPolicy::AutoQueue,
            default_ttl_ms: 1_800_000,
            default_grace_period_ms: 30_000,
            auth: RemoteAuthConfig::SshAgent,
            host_key_policy: HostKeyPolicy::StrictKnownHosts,
            jump_target_id: None,
            proxy_command_argv: Vec::new(),
            cloud_preset_id: None,
            cloud_params: BTreeMap::new(),
            passphrase: Some(passphrase.to_owned()),
            private_key_pem: Some(private_key.to_owned()),
        };
        let create_debug = format!("{create_remote:?}");
        assert!(!create_debug.contains(passphrase));
        assert!(!create_debug.contains("canary-key-body"));
        assert!(create_debug.contains("[redacted]"));

        let update_remote = RemoteTargetUpdateParams {
            target_id: "tgt_1".to_owned(),
            name: None,
            transport: None,
            host: None,
            port: None,
            default_os_user: None,
            allow_subscopes: None,
            default_conflict_policy: None,
            default_ttl_ms: None,
            default_grace_period_ms: None,
            auth: None,
            host_key_policy: None,
            jump_target_id: None,
            proxy_command_argv: None,
            cloud_preset_id: None,
            cloud_params: None,
            passphrase: Some(passphrase.to_owned()),
            private_key_pem: Some(private_key.to_owned()),
        };
        let update_debug = format!("{update_remote:?}");
        assert!(!update_debug.contains(passphrase));
        assert!(!update_debug.contains("canary-key-body"));
        assert!(update_debug.contains("[redacted]"));

        let db_password = "super-secret-db-password-canary";
        let create_db = DbProfileCreateParams {
            workspace_id: "ws_1".to_owned(),
            name: "prod-ro".to_owned(),
            engine: DbEngineKind::Postgres,
            host: Some("db.internal".to_owned()),
            port: Some(5432),
            database_name: "app".to_owned(),
            username: Some("readonly".to_owned()),
            sqlite_path: None,
            password: Some(db_password.to_owned()),
            tunnel: DbTunnelConfig::Direct,
            read_only_mode: true,
        };
        let db_debug = format!("{create_db:?}");
        assert!(!db_debug.contains(db_password));
        assert!(db_debug.contains("[redacted]"));
    }

    #[test]
    fn workflow_nodeのlease_badge省略時の後方互換とラウンドトリップが成立する() {
        let legacy_json = r#"{
            "node_id": "node_1",
            "node_type": "session",
            "title": "Worker",
            "tone": "running",
            "session_status": "running",
            "pending_attention_count": 0
        }"#;
        let legacy: WorkflowNode =
            serde_json::from_str(legacy_json).expect("deserialize legacy WorkflowNode");
        assert_eq!(legacy.lease_badge, None);

        let with_badge = WorkflowNode {
            lease_badge: Some(WorkflowLeaseBadge {
                lease_id: "lse_1".to_owned(),
                target_id: "tgt_1".to_owned(),
                target_name: "gpu-01".to_owned(),
                os_user: "deploy".to_owned(),
                scope: "*".to_owned(),
                state: LeaseState::Active,
                lease_epoch: 3,
                queue_position: None,
            }),
            ..legacy
        };
        let encoded = serde_json::to_value(&with_badge).expect("serialize");
        assert_eq!(encoded["lease_badge"]["lease_epoch"], 3);
        let decoded: WorkflowNode = serde_json::from_value(encoded).expect("deserialize");
        assert_eq!(decoded, with_badge);
    }

    #[test]
    fn m4デーモンイベント7バリアントがタグ付きでシリアライズされる() {
        let lease = LeaseRecord {
            lease_id: "lse_1".to_owned(),
            key: LeaseKey {
                target_id: "tgt_1".to_owned(),
                os_user: "deploy".to_owned(),
                scope: "*".to_owned(),
            },
            state: LeaseState::Active,
            lease_epoch: 1,
            owner_daemon_id: "dmn_1".to_owned(),
            workspace_id: Some("ws_1".to_owned()),
            session_id: Some("ses_1".to_owned()),
            holder_label: "agent-1".to_owned(),
            conflict_policy: LeaseConflictPolicy::AutoQueue,
            queue_position: None,
            conflict_attention_id: None,
            ttl_ms: 1_800_000,
            grace_period_ms: 30_000,
            acquired_at_ms: Some(1_700_000_000_000),
            expires_at_ms: Some(1_700_001_800_000),
            grace_until_ms: None,
            ended_at_ms: None,
            end_reason: None,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        };
        assert_eq!(
            serde_json::to_value(DaemonEvent::LeaseUpdated {
                lease: Box::new(lease.clone()),
            })
            .unwrap()["type"],
            "lease_updated"
        );
        assert_eq!(
            serde_json::to_value(DaemonEvent::LeaseQueueUpdated {
                queue: Box::new(LeaseQueueSnapshot {
                    target_id: "tgt_1".to_owned(),
                    os_user: "deploy".to_owned(),
                    current_fencing_epoch: 1,
                    active_leases: vec![lease],
                    queued_leases: Vec::new(),
                }),
            })
            .unwrap()["type"],
            "lease_queue_updated"
        );
        assert_eq!(
            serde_json::to_value(DaemonEvent::RemoteAuditLogged {
                entry: Box::new(RemoteAuditLog {
                    audit_id: "aud_1".to_owned(),
                    target_id: "tgt_1".to_owned(),
                    os_user: "deploy".to_owned(),
                    scope: "*".to_owned(),
                    lease_id: Some("lse_1".to_owned()),
                    lease_epoch: Some(1),
                    workspace_id: Some("ws_1".to_owned()),
                    session_id: Some("ses_1".to_owned()),
                    action: RemoteAuditAction::RemoteExec,
                    command_or_path_masked: "echo [REDACTED]".to_owned(),
                    outcome: RemoteAuditOutcome::Ok,
                    duration_ms: Some(42),
                    created_at_ms: 1_700_000_000_000,
                }),
            })
            .unwrap()["type"],
            "remote_audit_logged"
        );
        assert_eq!(
            serde_json::to_value(DaemonEvent::RemoteTargetUpdated {
                target: Box::new(RemoteTargetRecord {
                    target_id: "tgt_1".to_owned(),
                    workspace_id: Some("ws_1".to_owned()),
                    name: "gpu-01".to_owned(),
                    transport: RemoteTransportKind::DirectSsh,
                    host: "10.0.0.10".to_owned(),
                    port: 22,
                    default_os_user: "deploy".to_owned(),
                    allow_subscopes: false,
                    default_conflict_policy: LeaseConflictPolicy::AutoQueue,
                    default_ttl_ms: 1_800_000,
                    default_grace_period_ms: 30_000,
                    auth: RemoteAuthConfig::SshAgent,
                    host_key_policy: HostKeyPolicy::StrictKnownHosts,
                    jump_target_id: None,
                    proxy_command_argv: Vec::new(),
                    cloud_preset_id: None,
                    cloud_params: BTreeMap::new(),
                    created_at_ms: 1_700_000_000_000,
                    updated_at_ms: 1_700_000_000_000,
                }),
            })
            .unwrap()["type"],
            "remote_target_updated"
        );
        assert_eq!(
            serde_json::to_value(DaemonEvent::RemoteTargetDeleted {
                target_id: "tgt_1".to_owned(),
            })
            .unwrap()["type"],
            "remote_target_deleted"
        );
        assert_eq!(
            serde_json::to_value(DaemonEvent::DbProfileUpdated {
                profile: Box::new(DbProfileRecord {
                    profile_id: "dbp_1".to_owned(),
                    workspace_id: "ws_1".to_owned(),
                    name: "local-sqlite".to_owned(),
                    engine: DbEngineKind::Sqlite,
                    host: None,
                    port: None,
                    database_name: "main".to_owned(),
                    username: None,
                    sqlite_path: Some("/tmp/test.db".to_owned()),
                    password_keyring_ref: None,
                    tunnel: DbTunnelConfig::Direct,
                    read_only_mode: true,
                    created_at_ms: 1_700_000_000_000,
                    updated_at_ms: 1_700_000_000_000,
                }),
            })
            .unwrap()["type"],
            "db_profile_updated"
        );
        assert_eq!(
            serde_json::to_value(DaemonEvent::DbProfileDeleted {
                workspace_id: "ws_1".to_owned(),
                profile_id: "dbp_1".to_owned(),
            })
            .unwrap()["type"],
            "db_profile_deleted"
        );
    }

    #[test]
    fn m5エラーコードとrpcメソッド定数が正しく定義されている() {
        let codes = [
            (
                ErrorCode::PairingExpiredOrInvalid,
                "\"pairing_expired_or_invalid\"",
            ),
            (
                ErrorCode::WebauthnVerificationFailed,
                "\"webauthn_verification_failed\"",
            ),
            (
                ErrorCode::PasskeyCloneDetected,
                "\"passkey_clone_detected\"",
            ),
            (ErrorCode::ForbiddenOrigin, "\"forbidden_origin\""),
            (ErrorCode::SsrfBlocked, "\"ssrf_blocked\""),
            (ErrorCode::ImportParseFailed, "\"import_parse_failed\""),
        ];
        for (code, expected) in codes {
            assert_eq!(serde_json::to_string(&code).expect("serialize"), expected);
        }

        assert_eq!(rpc_methods::REMOTE_ACCESS_STATUS, "remote_access.status");
        assert_eq!(
            rpc_methods::REMOTE_ACCESS_PAIRING_START,
            "remote_access.pairing.start"
        );
        assert_eq!(
            rpc_methods::REMOTE_ACCESS_DEVICE_LIST,
            "remote_access.device.list"
        );
        assert_eq!(
            rpc_methods::REMOTE_ACCESS_DEVICE_REVOKE,
            "remote_access.device.revoke"
        );
        assert_eq!(rpc_methods::PUSH_VAPID_PUBLIC_KEY, "push.vapid.public_key");
        assert_eq!(rpc_methods::PUSH_SUBSCRIBE, "push.subscribe");
        assert_eq!(rpc_methods::PUSH_UNSUBSCRIBE, "push.unsubscribe");
        assert_eq!(
            rpc_methods::PUSH_SUBSCRIPTION_LIST,
            "push.subscription.list"
        );
        assert_eq!(rpc_methods::PUSH_TEST, "push.test");
        assert_eq!(rpc_methods::PUSH_WEBHOOK_LIST, "push.webhook.list");
        assert_eq!(rpc_methods::PUSH_WEBHOOK_UPSERT, "push.webhook.upsert");
        assert_eq!(rpc_methods::PUSH_WEBHOOK_DELETE, "push.webhook.delete");
        assert_eq!(rpc_methods::IMPORT_DISCOVER, "import.discover");
        assert_eq!(rpc_methods::IMPORT_PREVIEW, "import.preview");
        assert_eq!(rpc_methods::IMPORT_EXECUTE, "import.execute");
        assert_eq!(rpc_methods::SESSION_FORK, "session.fork");
    }

    #[test]
    fn m5秘密入力パラメータのdebug出力に平文が漏れない() {
        let webhook_params = PushWebhookUpsertParams {
            webhook_id: None,
            kind: WebhookKind::Discord,
            name: "ops".to_owned(),
            url: Some("https://discord.com/api/webhooks/123456/secret-webhook-token".to_owned()),
            bearer_token: Some("secret-ntfy-bearer-token".to_owned()),
            enabled: true,
            enabled_kinds: vec![AttentionKind::ToolApproval],
        };
        let webhook_debug = format!("{webhook_params:?}");
        assert!(!webhook_debug.contains("secret-webhook-token"));
        assert!(!webhook_debug.contains("secret-ntfy-bearer-token"));
        assert!(webhook_debug.contains("[redacted]"));

        let redeem_req = PairingRedeemRequest {
            token: "secret-pairing-token-canary".to_owned(),
        };
        assert!(!format!("{redeem_req:?}").contains("secret-pairing-token-canary"));

        let redeem_res = PairingRedeemResponse {
            pairing_id: "pair_1".to_owned(),
            registration_ticket: "secret-ticket-canary".to_owned(),
            ticket_expires_at_ms: 1_700_000_120_000,
            device_label_hint: Some("Phone".to_owned()),
        };
        assert!(!format!("{redeem_res:?}").contains("secret-ticket-canary"));

        let reg_start = WebAuthnRegisterStartRequest {
            registration_ticket: "secret-ticket-canary".to_owned(),
            device_name: "Phone".to_owned(),
        };
        assert!(!format!("{reg_start:?}").contains("secret-ticket-canary"));

        let pairing_result = RemotePairingStartResult {
            pairing_id: "pair_1".to_owned(),
            pairing_url: "https://host.ts.net/pair#token=secret-qr-token-canary".to_owned(),
            qr_svg: "<svg>secret-qr-svg-canary</svg>".to_owned(),
            expires_at_ms: 1_700_000_060_000,
            ttl_secs: 60,
        };
        let pairing_debug = format!("{pairing_result:?}");
        assert!(!pairing_debug.contains("secret-qr-token-canary"));
        assert!(!pairing_debug.contains("secret-qr-svg-canary"));
        assert!(pairing_debug.contains("[redacted]"));

        let push_sub = PushSubscribeParams {
            endpoint: "https://fcm.googleapis.com/fcm/send/secret-push-endpoint-canary".to_owned(),
            p256dh_b64url: "public-p256dh-key".to_owned(),
            auth_b64url: "secret-push-auth-canary".to_owned(),
            enabled_kinds: Some(vec![AttentionKind::ToolApproval]),
        };
        let push_sub_debug = format!("{push_sub:?}");
        assert!(!push_sub_debug.contains("secret-push-endpoint-canary"));
        assert!(!push_sub_debug.contains("secret-push-auth-canary"));
        assert!(push_sub_debug.contains("[redacted]"));

        let push_unsub = PushUnsubscribeParams {
            endpoint: Some("https://fcm.googleapis.com/fcm/send/secret-unsub-canary".to_owned()),
            subscription_id: Some("sub_1".to_owned()),
        };
        let push_unsub_debug = format!("{push_unsub:?}");
        assert!(!push_unsub_debug.contains("secret-unsub-canary"));
        assert!(push_unsub_debug.contains("[redacted]"));
    }

    #[test]
    fn m5デーモンイベント5バリアントがタグ付きでシリアライズされる() {
        let device = PasskeyDeviceRecord {
            device_id: "dev_1".to_owned(),
            device_name: "Mobile".to_owned(),
            rp_id: "host.ts.net".to_owned(),
            aaguid: "00000000-0000-0000-0000-000000000000".to_owned(),
            transports: vec!["internal".to_owned()],
            created_at_ms: 1_700_000_000_000,
            last_used_at_ms: None,
            revoked_at_ms: None,
            active_session_count: 1,
        };
        assert_eq!(
            serde_json::to_value(DaemonEvent::RemoteDevicePaired { device }).unwrap()["type"],
            "remote_device_paired"
        );
        assert_eq!(
            serde_json::to_value(DaemonEvent::RemoteDeviceRevoked {
                device_id: "dev_1".to_owned(),
            })
            .unwrap()["type"],
            "remote_device_revoked"
        );

        let sub = PushSubscriptionSummary {
            subscription_id: "sub_1".to_owned(),
            device_id: Some("dev_1".to_owned()),
            endpoint_masked: "https://push.example.invalid/***(a1b2c3d4)".to_owned(),
            enabled_kinds: vec![AttentionKind::ToolApproval],
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
            last_success_at_ms: None,
            last_failure_reason: None,
            consecutive_failures: 0,
        };
        assert_eq!(
            serde_json::to_value(DaemonEvent::PushSubscriptionUpdated { subscription: sub })
                .unwrap()["type"],
            "push_subscription_updated"
        );
        assert_eq!(
            serde_json::to_value(DaemonEvent::PushSubscriptionRemoved {
                subscription_id: "sub_1".to_owned(),
                reason: "gone_410".to_owned(),
            })
            .unwrap()["type"],
            "push_subscription_removed"
        );

        let import_record = ImportedSessionRecord {
            import_id: "imp_1".to_owned(),
            session_id: "ses_1".to_owned(),
            workspace_id: "ws_1".to_owned(),
            source_kind: ImportSourceKind::Codex,
            source_session_key: "codex:abc".to_owned(),
            source_file_sha256: "deadbeef".to_owned(),
            source_display_hint: "rollout-1.jsonl".to_owned(),
            upstream_session_id: Some("abc".to_owned()),
            native_resume_supported: true,
            native_resume_driver_id: Some("acp:codex".to_owned()),
            imported_turn_count: 2,
            imported_message_count: 4,
            imported_event_count: 6,
            imported_at_ms: 1_700_000_000_000,
        };
        let session = SessionSummary {
            session_id: "ses_1".to_owned(),
            workspace_id: "ws_1".to_owned(),
            driver_id: "acp:codex".to_owned(),
            title: "Imported".to_owned(),
            status: SessionStatus::Idle,
            target: ExecutionTarget::Local {
                working_dir: "/repo".to_owned(),
            },
            external_session_id: Some("abc".to_owned()),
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
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        };
        assert_eq!(
            serde_json::to_value(DaemonEvent::SessionImported {
                import_record,
                session: Box::new(session),
            })
            .unwrap()["type"],
            "session_imported"
        );
    }

    #[test]
    fn リソースモニター共有契約とpermission_deniedがjsonラウンドトリップしts定義に不整型を含まない()
    {
        assert_eq!(
            serde_json::to_string(&ErrorCode::PermissionDenied).expect("serialize"),
            "\"permission_denied\""
        );
        assert_eq!(
            rpc_methods::SYSTEM_RESOURCES_SNAPSHOT,
            "system.resources.snapshot"
        );
        assert_eq!(
            rpc_methods::SYSTEM_PROCESS_TERMINATE,
            "system.process.terminate"
        );

        let snap_params = SystemResourcesSnapshotParams {
            workspace_id: Some("ws_1".to_owned()),
        };
        let decoded_params: SystemResourcesSnapshotParams =
            serde_json::from_str(&serde_json::to_string(&snap_params).expect("serialize"))
                .expect("deserialize");
        assert_eq!(decoded_params, snap_params);

        let proc_entry = ProcessResourceEntry {
            pid: 4242,
            ppid: Some(1000),
            name: "cargo".to_owned(),
            cpu_percent: 12.5,
            memory_bytes: 128 * 1024 * 1024,
            uptime_secs: 95,
            started_at_ms: Some(1_700_000_000_000),
            depth: 1,
            command_line: "cargo test --workspace".to_owned(),
        };
        let snapshot = SystemResourcesSnapshotResult {
            captured_at_ms: 1_700_000_095_000,
            system: SystemResourceSummary {
                total_cpu_percent: 25.0,
                logical_cpu_count: 8,
                total_memory_bytes: 16 * 1024 * 1024 * 1024,
                used_memory_bytes: 6 * 1024 * 1024 * 1024,
            },
            daemon: DaemonResourceSummary {
                pid: 1000,
                daemon_name: "nexumd".to_owned(),
                cpu_percent: 0.4,
                memory_bytes: 18 * 1024 * 1024,
                uptime_ms: 120_000,
            },
            sessions: vec![SessionResourceGroup {
                session_id: "ses_1".to_owned(),
                workspace_id: "ws_1".to_owned(),
                workspace_name: "demo".to_owned(),
                session_title: "Build".to_owned(),
                driver_id: "nexum-harness".to_owned(),
                status: SessionStatus::Running,
                total_cpu_percent: 12.5,
                total_memory_bytes: 128 * 1024 * 1024,
                process_count: 1,
                in_process_harness: true,
                processes: vec![proc_entry.clone()],
            }],
            ptys: vec![PtyResourceGroup {
                pty_id: "pty_1".to_owned(),
                workspace_id: "ws_1".to_owned(),
                workspace_name: "demo".to_owned(),
                shell: "pwsh".to_owned(),
                cwd: "/repo".to_owned(),
                alive: true,
                total_cpu_percent: 0.2,
                total_memory_bytes: 24 * 1024 * 1024,
                process_count: 1,
                processes: vec![proc_entry],
            }],
        };
        let decoded_snap: SystemResourcesSnapshotResult =
            serde_json::from_str(&serde_json::to_string(&snapshot).expect("serialize"))
                .expect("deserialize");
        assert_eq!(decoded_snap, snapshot);

        let term_params = SystemProcessTerminateParams {
            pid: 4242,
            force: Some(false),
        };
        let decoded_term_params: SystemProcessTerminateParams =
            serde_json::from_str(&serde_json::to_string(&term_params).expect("serialize"))
                .expect("deserialize");
        assert_eq!(decoded_term_params, term_params);

        let term_result = SystemProcessTerminateResult {
            pid: 4242,
            terminated: true,
            already_exited: false,
            signal_sent: "SIGTERM".to_owned(),
        };
        let decoded_term_result: SystemProcessTerminateResult =
            serde_json::from_str(&serde_json::to_string(&term_result).expect("serialize"))
                .expect("deserialize");
        assert_eq!(decoded_term_result, term_result);

        let ts = render_typescript_definitions();
        assert!(
            !ts.contains("bigint"),
            "TS definitions must not contain bigint"
        );
        assert!(
            !ts.contains("Record<symbol, never>"),
            "TS definitions must not contain Record<symbol, never>"
        );
        assert!(ts.contains("\"permission_denied\""));
        for type_name in [
            "SystemResourcesSnapshotParams",
            "SystemResourceSummary",
            "DaemonResourceSummary",
            "ProcessResourceEntry",
            "SessionResourceGroup",
            "PtyResourceGroup",
            "SystemResourcesSnapshotResult",
            "SystemProcessTerminateParams",
            "SystemProcessTerminateResult",
        ] {
            assert!(
                ts.contains(&format!("export type {type_name} =")),
                "missing TS export for {type_name}"
            );
        }
    }

    #[test]
    fn v1_2_ワーカーシャットダウンと略語アシスト共有契約がjsonラウンドトリップしts定義に不整型を含まない()
     {
        assert_eq!(rpc_methods::GLOSSARY_LIST, "glossary.list");
        assert_eq!(rpc_methods::GLOSSARY_UPSERT, "glossary.upsert");
        assert_eq!(rpc_methods::GLOSSARY_DELETE, "glossary.delete");
        assert_eq!(rpc_methods::GLOSSARY_SETTINGS_GET, "glossary.settings.get");
        assert_eq!(
            rpc_methods::GLOSSARY_SETTINGS_UPDATE,
            "glossary.settings.update"
        );
        assert_eq!(rpc_methods::GLOSSARY_EXPLAIN, "glossary.explain");

        let shutdown_default: SystemShutdownParams =
            serde_json::from_str("{}").expect("deserialize empty SystemShutdownParams");
        assert_eq!(shutdown_default, SystemShutdownParams::default());
        let shutdown_preserve = SystemShutdownParams {
            preserve_workers: Some(true),
        };
        let decoded_shutdown: SystemShutdownParams = serde_json::from_str(
            &serde_json::to_string(&shutdown_preserve).expect("serialize SystemShutdownParams"),
        )
        .expect("deserialize SystemShutdownParams");
        assert_eq!(decoded_shutdown, shutdown_preserve);

        let entry = GlossaryEntryRecord {
            entry_id: "gls_1".to_owned(),
            scope: GlossaryScope::Workspace,
            project_id: None,
            workspace_id: Some("ws_1".to_owned()),
            session_id: None,
            term: "C1".to_owned(),
            term_key: "C1".to_owned(),
            aliases: vec!["Branch Coverage".to_owned()],
            expansion: Some("Branch Coverage".to_owned()),
            summary: "分岐網羅基準".to_owned(),
            context_note: Some("単体テスト計測で利用".to_owned()),
            category: GlossaryCategoryKind::Testing,
            extra_senses: vec![GlossaryExtraSense {
                expansion: Some("Tier-1 Cache".to_owned()),
                summary: "第1階層キャッシュ".to_owned(),
                category: GlossaryCategoryKind::Architecture,
            }],
            source: GlossaryEntrySource::AgentCache,
            agent_driver_id: Some("nexum-harness".to_owned()),
            agent_model: Some("openai::gpt-4.1-mini".to_owned()),
            created_at_ms: 1_765_620_000_000,
            updated_at_ms: 1_765_620_000_100,
        };
        let decoded_entry: GlossaryEntryRecord = serde_json::from_str(
            &serde_json::to_string(&entry).expect("serialize GlossaryEntryRecord"),
        )
        .expect("deserialize GlossaryEntryRecord");
        assert_eq!(decoded_entry, entry);

        let list_params = GlossaryListParams {
            scope: None,
            project_id: None,
            workspace_id: Some("ws_1".to_owned()),
            session_id: None,
            include_global: Some(true),
        };
        let decoded_list_params: GlossaryListParams = serde_json::from_str(
            &serde_json::to_string(&list_params).expect("serialize GlossaryListParams"),
        )
        .expect("deserialize GlossaryListParams");
        assert_eq!(decoded_list_params, list_params);

        let upsert_params = GlossaryUpsertParams {
            scope: GlossaryScope::Workspace,
            project_id: None,
            workspace_id: Some("ws_1".to_owned()),
            session_id: None,
            term: "C1".to_owned(),
            aliases: vec!["Branch Coverage".to_owned()],
            expansion: Some("Branch Coverage".to_owned()),
            summary: "分岐網羅基準".to_owned(),
            context_note: None,
            category: GlossaryCategoryKind::Testing,
            extra_senses: vec![],
            source: Some(GlossaryEntrySource::Manual),
        };
        let decoded_upsert: GlossaryUpsertParams = serde_json::from_str(
            &serde_json::to_string(&upsert_params).expect("serialize GlossaryUpsertParams"),
        )
        .expect("deserialize GlossaryUpsertParams");
        assert_eq!(decoded_upsert, upsert_params);

        let settings = GlossarySettings {
            annotations_enabled: true,
            highlight_unknown_acronyms: true,
            auto_extract_conversation: true,
            agent_enabled: false,
            driver_id: Some("nexum-harness".to_owned()),
            model_override: Some("openai::gpt-4.1-mini".to_owned()),
            harness_name: Some("default".to_owned()),
            auto_cache: true,
            max_context_chars: 300,
            timeout_secs: 25,
            updated_at_ms: 1_765_620_000_200,
        };
        let decoded_settings: GlossarySettings = serde_json::from_str(
            &serde_json::to_string(&settings).expect("serialize GlossarySettings"),
        )
        .expect("deserialize GlossarySettings");
        assert_eq!(decoded_settings, settings);

        let explain_params = GlossaryExplainParams {
            workspace_id: "ws_1".to_owned(),
            project_id: None,
            session_id: None,
            cache_scope: None,
            term: "C1".to_owned(),
            context_excerpt: "C1カバレッジを計測する".to_owned(),
            language: GlossaryLanguage::Ja,
            force_refresh: false,
        };
        let decoded_explain_params: GlossaryExplainParams = serde_json::from_str(
            &serde_json::to_string(&explain_params).expect("serialize GlossaryExplainParams"),
        )
        .expect("deserialize GlossaryExplainParams");
        assert_eq!(decoded_explain_params, explain_params);

        let explain_result = GlossaryExplainResult {
            term: "C1".to_owned(),
            term_key: "C1".to_owned(),
            expansion: Some("Branch Coverage".to_owned()),
            summary: "分岐網羅基準".to_owned(),
            context_note: None,
            category: GlossaryCategoryKind::Testing,
            driver_id: "nexum-harness".to_owned(),
            model_used: Some("openai::gpt-4.1-mini".to_owned()),
            cached: false,
            saved_entry: Some(entry),
            input_tokens: Some(180),
            output_tokens: Some(90),
            duration_ms: 420,
        };
        let decoded_explain_result: GlossaryExplainResult = serde_json::from_str(
            &serde_json::to_string(&explain_result).expect("serialize GlossaryExplainResult"),
        )
        .expect("deserialize GlossaryExplainResult");
        assert_eq!(decoded_explain_result, explain_result);

        let ts = render_typescript_definitions();
        assert!(
            !ts.contains("bigint"),
            "TS definitions must not contain bigint"
        );
        assert!(
            !ts.contains("Record<symbol, never>"),
            "TS definitions must not contain Record<symbol, never>"
        );
        for type_name in [
            "SystemShutdownParams",
            "GlossaryScope",
            "GlossaryEntrySource",
            "GlossaryCategoryKind",
            "GlossaryExtraSense",
            "GlossaryEntryRecord",
            "GlossaryListParams",
            "GlossaryListResult",
            "GlossaryUpsertParams",
            "GlossaryUpsertResult",
            "GlossaryDeleteParams",
            "GlossaryDeleteResult",
            "GlossarySettings",
            "GlossarySettingsUpdateParams",
            "GlossaryLanguage",
            "GlossaryExplainParams",
            "GlossaryExplainResult",
        ] {
            assert!(
                ts.contains(&format!("export type {type_name} =")),
                "missing TS export for {type_name}"
            );
        }
    }

    #[test]
    fn v1_3_ダイレクト引継ぎとローカルパス参照の共有契約がラウンドトリップし不整型を含まない() {
        assert_eq!(rpc_methods::FS_BROWSE_LOCAL, "fs.browse_local");

        let all_sources = [
            (ImportSourceKind::T3Code, "t3_code"),
            (ImportSourceKind::Antigravity, "antigravity"),
            (ImportSourceKind::ClaudeCode, "claude_code"),
            (ImportSourceKind::Codex, "codex"),
            (ImportSourceKind::GeminiCli, "gemini_cli"),
            (ImportSourceKind::Opencode, "opencode"),
            (ImportSourceKind::Cursor, "cursor"),
            (ImportSourceKind::GithubCopilot, "github_copilot"),
            (ImportSourceKind::Cline, "cline"),
            (ImportSourceKind::RooCode, "roo_code"),
            (ImportSourceKind::ContinueDev, "continue_dev"),
            (ImportSourceKind::Aider, "aider"),
        ];
        for (kind, expected_str) in all_sources {
            assert_eq!(kind.as_str(), expected_str);
            assert_eq!(ImportSourceKind::from_db_str(expected_str), Some(kind));
            let json = serde_json::to_string(&kind).expect("serialize ImportSourceKind");
            assert_eq!(json, format!("\"{expected_str}\""));
            let decoded: ImportSourceKind =
                serde_json::from_str(&json).expect("deserialize ImportSourceKind");
            assert_eq!(decoded, kind);
        }
        assert_eq!(ImportSourceKind::from_db_str("unknown"), None);

        for (mode, expected_str) in [
            (ImportContinuationMode::NativeResume, "native_resume"),
            (ImportContinuationMode::DirectHandover, "direct_handover"),
            (ImportContinuationMode::ReadOnlyArchive, "read_only_archive"),
        ] {
            assert_eq!(mode.as_str(), expected_str);
            assert_eq!(
                ImportContinuationMode::from_db_str(expected_str),
                Some(mode)
            );
            let json = serde_json::to_string(&mode).expect("serialize ImportContinuationMode");
            assert_eq!(json, format!("\"{expected_str}\""));
            let decoded: ImportContinuationMode =
                serde_json::from_str(&json).expect("deserialize ImportContinuationMode");
            assert_eq!(decoded, mode);
        }
        assert_eq!(ImportContinuationMode::from_db_str("other"), None);

        // 旧 ImportExecuteParams JSON ペイロードの完全上位互換確認
        let legacy_exec_json = r#"{
            "workspace_id": "ws_1",
            "source_kind": "codex",
            "source_path": "/tmp/rollout.jsonl",
            "bind_native_resume": true
        }"#;
        let legacy_exec: ImportExecuteParams =
            serde_json::from_str(legacy_exec_json).expect("deserialize legacy ImportExecuteParams");
        assert_eq!(legacy_exec.workspace_id.as_deref(), Some("ws_1"));
        assert_eq!(legacy_exec.source_kind, ImportSourceKind::Codex);
        assert_eq!(legacy_exec.bind_native_resume, Some(true));
        assert_eq!(legacy_exec.source_session_key, None);
        assert_eq!(legacy_exec.auto_create_workspace, None);
        assert_eq!(legacy_exec.workspace_root_override, None);

        // ワークスペース省略の新規 ImportExecuteParams
        let zero_friction_exec: ImportExecuteParams = serde_json::from_str(
            r#"{"source_kind":"t3_code","source_path":"/tmp/statev2.sqlite","source_session_key":"t3_code:thr_1"}"#,
        )
        .expect("deserialize zero-friction ImportExecuteParams");
        assert_eq!(zero_friction_exec.workspace_id, None);
        assert_eq!(
            zero_friction_exec.source_session_key.as_deref(),
            Some("t3_code:thr_1")
        );

        // fs.browse_local ラウンドトリップ
        let browse_default: FsBrowseLocalParams =
            serde_json::from_str("{}").expect("deserialize empty FsBrowseLocalParams");
        assert_eq!(browse_default, FsBrowseLocalParams::default());

        let browse_params = FsBrowseLocalParams {
            path: Some("/repo".to_owned()),
            include_files: true,
            include_hidden: false,
            extensions: vec!["sqlite".to_owned(), "db".to_owned()],
            limit: Some(200),
        };
        let decoded_browse_params: FsBrowseLocalParams = serde_json::from_str(
            &serde_json::to_string(&browse_params).expect("serialize FsBrowseLocalParams"),
        )
        .expect("deserialize FsBrowseLocalParams");
        assert_eq!(decoded_browse_params, browse_params);

        let browse_result = FsBrowseLocalResult {
            current_path: "/repo".to_owned(),
            parent_path: Some("/".to_owned()),
            entries: vec![
                FsBrowseEntry {
                    name: "src".to_owned(),
                    path: "/repo/src".to_owned(),
                    kind: FsBrowseEntryKind::Directory,
                    is_hidden: false,
                    is_symlink: false,
                },
                FsBrowseEntry {
                    name: "app.sqlite".to_owned(),
                    path: "/repo/app.sqlite".to_owned(),
                    kind: FsBrowseEntryKind::File,
                    is_hidden: false,
                    is_symlink: false,
                },
            ],
            truncated: false,
            quick_roots: vec![
                FsQuickRoot {
                    label: "Home".to_owned(),
                    path: "/home/dev".to_owned(),
                    kind: FsQuickRootKind::Home,
                },
                FsQuickRoot {
                    label: "/".to_owned(),
                    path: "/".to_owned(),
                    kind: FsQuickRootKind::Root,
                },
            ],
        };
        let decoded_browse_result: FsBrowseLocalResult = serde_json::from_str(
            &serde_json::to_string(&browse_result).expect("serialize FsBrowseLocalResult"),
        )
        .expect("deserialize FsBrowseLocalResult");
        assert_eq!(decoded_browse_result, browse_result);

        let ts = render_typescript_definitions();
        assert!(
            !ts.contains("bigint"),
            "TS definitions must not contain bigint"
        );
        assert!(
            !ts.contains("Record<symbol, never>"),
            "TS definitions must not contain Record<symbol, never>"
        );
        for type_name in [
            "ImportContinuationMode",
            "FsBrowseEntryKind",
            "FsQuickRootKind",
            "FsQuickRoot",
            "FsBrowseEntry",
            "FsBrowseLocalParams",
            "FsBrowseLocalResult",
        ] {
            assert!(
                ts.contains(&format!("export type {type_name} =")),
                "missing TS export for {type_name}"
            );
        }
    }

    #[test]
    fn v1_5統合共有契約がjsonラウンドトリップしts定義に不整型を含まない() {
        assert_eq!(rpc_methods::PROJECT_LIST, "project.list");
        assert_eq!(rpc_methods::PROJECT_CREATE, "project.create");
        assert_eq!(rpc_methods::PROJECT_UPDATE, "project.update");
        assert_eq!(rpc_methods::PROJECT_DELETE, "project.delete");
        assert_eq!(rpc_methods::PROJECT_REORDER, "project.reorder");
        assert_eq!(rpc_methods::WORKSPACE_UPDATE, "workspace.update");
        assert_eq!(rpc_methods::WORKSPACE_REORDER, "workspace.reorder");
        assert_eq!(
            rpc_methods::WORKSPACE_SEARCH_FILES,
            "workspace.search_files"
        );
        assert_eq!(rpc_methods::WORKSPACE_LIST_SKILLS, "workspace.list_skills");
        assert_eq!(rpc_methods::SESSION_UPDATE, "session.update");
        assert_eq!(rpc_methods::SESSION_DELETE, "session.delete");
        assert_eq!(rpc_methods::SESSION_SET_COMPLETED, "session.set_completed");
        assert_eq!(rpc_methods::SESSION_REORDER, "session.reorder");
        assert_eq!(
            rpc_methods::SESSION_STAGE_ATTACHMENT,
            "session.stage_attachment"
        );
        assert_eq!(rpc_methods::PTY_DELETE, "pty.delete");
        assert_eq!(rpc_methods::GITHUB_SUMMARY, "github.summary");
        assert_eq!(rpc_methods::USAGE_SUMMARY, "usage.summary");
        assert_eq!(rpc_methods::GLOSSARY_IMPORT_SCOPE, "glossary.import_scope");
        assert_eq!(rpc_methods::FS_PREVIEW_IMAGE, "fs.preview_image");

        let project = ProjectRecord {
            project_id: "proj_1".to_owned(),
            name: "Core Platform".to_owned(),
            color: Some("#3b82f6".to_owned()),
            description: Some("横断プロジェクト".to_owned()),
            sort_order: 1000,
            is_collapsed: false,
            created_at_ms: 1_765_700_000_000,
            updated_at_ms: 1_765_700_000_100,
        };
        let decoded_project: ProjectRecord = serde_json::from_str(
            &serde_json::to_string(&project).expect("serialize ProjectRecord"),
        )
        .expect("deserialize ProjectRecord");
        assert_eq!(decoded_project, project);

        let send_turn = SessionSendTurnParams {
            session_id: "ses_1".to_owned(),
            prompt: "確認してください".to_owned(),
            attachments: Some(vec![
                PromptAttachmentInput::Staged {
                    attachment_id: "att_1".to_owned(),
                },
                PromptAttachmentInput::HostPath {
                    path: "/repo/docs".to_owned(),
                    kind: PromptAttachmentKind::Directory,
                },
            ]),
            reasoning_effort: Some("high".to_owned()),
        };
        let decoded_send_turn: SessionSendTurnParams = serde_json::from_str(
            &serde_json::to_string(&send_turn).expect("serialize SessionSendTurnParams"),
        )
        .expect("deserialize SessionSendTurnParams");
        assert_eq!(decoded_send_turn, send_turn);

        // 旧形式 JSON からの後方互換デシリアライズ
        let legacy_workspace: WorkspaceRecord = serde_json::from_str(
            r#"{
                "workspace_id": "ws_v14",
                "name": "Legacy",
                "root_path": "/repo/legacy",
                "is_git_repo": true,
                "created_at_ms": 1700000000000,
                "updated_at_ms": 1700000000100
            }"#,
        )
        .expect("deserialize legacy v1.4 WorkspaceRecord");
        assert_eq!(legacy_workspace.workspace_id, "ws_v14");
        assert_eq!(legacy_workspace.sort_order, 0);
        assert!(!legacy_workspace.is_collapsed);
        assert!(legacy_workspace.dock_layout_json.is_none());

        let legacy_session: SessionSummary = serde_json::from_str(
            r#"{
                "session_id": "ses_v14",
                "workspace_id": "ws_v14",
                "driver_id": "mock",
                "title": "Legacy Session",
                "status": "idle",
                "target": { "kind": "local", "working_dir": "/repo/legacy" },
                "created_at_ms": 1700000000000,
                "updated_at_ms": 1700000000100
            }"#,
        )
        .expect("deserialize legacy v1.4 SessionSummary");
        assert_eq!(legacy_session.session_id, "ses_v14");
        assert!(legacy_session.project_id.is_none());
        assert_eq!(legacy_session.sort_order, 0);
        assert_eq!(legacy_session.project_sort_order, 0);
        assert!(legacy_session.completed_at_ms.is_none());
        assert!(legacy_session.reasoning_effort.is_none());
        assert!(legacy_session.last_turn_started_at_ms.is_none());
        assert!(legacy_session.last_output_at_ms.is_none());

        let legacy_send_turn: SessionSendTurnParams =
            serde_json::from_str(r#"{"session_id":"ses_1","prompt":"hello"}"#)
                .expect("deserialize legacy SessionSendTurnParams");
        assert!(legacy_send_turn.attachments.is_none());
        assert!(legacy_send_turn.reasoning_effort.is_none());

        let legacy_usage: NormalizedAgentEvent = serde_json::from_str(
            r#"{"kind":"usage_reported","input_tokens":100,"output_tokens":50}"#,
        )
        .expect("deserialize legacy UsageReported");
        assert_eq!(
            legacy_usage,
            NormalizedAgentEvent::UsageReported {
                turn_id: None,
                input_tokens: 100,
                output_tokens: 50,
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                cost_microdollars: None,
            }
        );

        let usage_result = UsageSummaryResult {
            captured_at_ms: 1_765_700_000_500,
            global: UsagePeriodSummary::default(),
            workspace: Some(UsagePeriodSummary::default()),
            active_session: Some(SessionUsageBreakdown {
                session_id: "ses_1".to_owned(),
                workspace_id: "ws_1".to_owned(),
                title: "Session 1".to_owned(),
                driver_id: "nexum-harness".to_owned(),
                auth_layer: AuthLayer::ApiKeyOrIam,
                model_label: Some("openai::gpt-4.1-mini".to_owned()),
                metrics: UsageMetricsBucket {
                    turn_count: 3,
                    input_tokens: 1200,
                    output_tokens: 600,
                    cached_input_tokens: 300,
                    cache_creation_input_tokens: 100,
                    estimated_cost_usd: 0.0125,
                    unpriced_tokens: 0,
                },
                compaction_count: 1,
                budget_gauge: Some(SessionBudgetGauge {
                    harness_name: "default".to_owned(),
                    limits_configured: true,
                    turns: Some(BudgetGaugeItem {
                        used: 3.0,
                        limit: 20.0,
                        remaining: 17.0,
                        ratio: 0.15,
                    }),
                    input_tokens: None,
                    cost_usd: None,
                }),
            }),
            top_sessions: vec![],
            quota_notes: vec![ProviderQuotaNote {
                driver_or_provider_id: "nexum-harness".to_owned(),
                display_name: "Nexum Harness".to_owned(),
                auth_layer: AuthLayer::ApiKeyOrIam,
                configured: true,
                pricing_available: true,
                quota_note_kind: QuotaNoteKind::HarnessBudgeted,
            }],
            selected_period: UsagePeriod::Last30d,
            window_totals: UsageWindowTotals::default(),
            cache_savings_microdollars: 0,
            by_provider: vec![],
            by_model: vec![],
            daily_series: vec![],
            quota_windows: vec![],
        };
        let decoded_usage: UsageSummaryResult = serde_json::from_str(
            &serde_json::to_string(&usage_result).expect("serialize UsageSummaryResult"),
        )
        .expect("deserialize UsageSummaryResult");
        assert_eq!(decoded_usage, usage_result);

        let import_params = GlossaryImportScopeParams {
            source: GlossaryScopeTarget {
                scope: GlossaryScope::Project,
                project_id: Some("proj_1".to_owned()),
                workspace_id: None,
                session_id: None,
            },
            target: GlossaryScopeTarget {
                scope: GlossaryScope::Session,
                project_id: None,
                workspace_id: None,
                session_id: Some("ses_1".to_owned()),
            },
            entry_ids: Some(vec!["gls_1".to_owned()]),
            conflict_policy: GlossaryConflictPolicy::Overwrite,
        };
        let decoded_import: GlossaryImportScopeParams = serde_json::from_str(
            &serde_json::to_string(&import_params).expect("serialize GlossaryImportScopeParams"),
        )
        .expect("deserialize GlossaryImportScopeParams");
        assert_eq!(decoded_import, import_params);

        let ts = render_typescript_definitions();
        assert!(
            !ts.contains("bigint"),
            "TS definitions must not contain bigint"
        );
        assert!(
            !ts.contains("Record<symbol, never>"),
            "TS definitions must not contain Record<symbol, never>"
        );
        for type_name in [
            "ProjectRecord",
            "ProjectListResult",
            "ProjectCreateParams",
            "ProjectUpdateParams",
            "ProjectDeleteParams",
            "ProjectDeleteResult",
            "ProjectReorderParams",
            "ProjectReorderResult",
            "WorkspaceUpdateParams",
            "WorkspaceReorderParams",
            "WorkspaceReorderResult",
            "WorkspaceSearchFilesParams",
            "WorkspaceFileCandidate",
            "WorkspaceSearchFilesResult",
            "WorkspaceListSkillsParams",
            "WorkspaceSkillItem",
            "WorkspaceListSkillsResult",
            "SessionUpdateParams",
            "SessionDeleteParams",
            "SessionDeleteResult",
            "SessionSetCompletedParams",
            "SessionSetCompletedResult",
            "SessionReorderScope",
            "SessionReorderParams",
            "SessionOrderEntry",
            "SessionReorderResult",
            "PtyDeleteParams",
            "PtyDeleteResult",
            "PromptAttachmentKind",
            "SessionStageAttachmentParams",
            "StagedAttachment",
            "PromptAttachmentInput",
            "GithubIssueStateFilter",
            "GithubSummaryParams",
            "GithubAvailabilityStatus",
            "GithubLabelChip",
            "GithubIssueItem",
            "GithubMilestoneItem",
            "GithubSummaryResult",
            "UsageSummaryParams",
            "UsageMetricsBucket",
            "UsagePeriodSummary",
            "BudgetGaugeItem",
            "SessionBudgetGauge",
            "SessionUsageBreakdown",
            "QuotaNoteKind",
            "ProviderQuotaNote",
            "UsageSummaryResult",
            "GlossaryScopeTarget",
            "GlossaryConflictPolicy",
            "GlossaryImportScopeParams",
            "GlossaryImportScopeResult",
            "FsPreviewImageParams",
            "FsPreviewImageResult",
        ] {
            assert!(
                ts.contains(&format!("export type {type_name} =")),
                "missing TS export for {type_name}"
            );
        }
    }

    #[test]
    fn v1_5_rc2ファイル読取とディレクトリ一覧共有契約がラウンドトリップしts定義に不整型を含まない()
    {
        assert_eq!(rpc_methods::FS_READ_FILE, "fs.read_file");
        assert_eq!(rpc_methods::FS_LIST_DIR, "fs.list_dir");

        for (kind, expected) in [
            (FsFileContentKind::Utf8Text, "\"utf8_text\""),
            (FsFileContentKind::Base64Binary, "\"base64_binary\""),
            (FsFileContentKind::MetadataOnly, "\"metadata_only\""),
        ] {
            let json = serde_json::to_string(&kind).expect("serialize FsFileContentKind");
            assert_eq!(json, expected);
            let decoded: FsFileContentKind =
                serde_json::from_str(&json).expect("deserialize FsFileContentKind");
            assert_eq!(decoded, kind);
        }

        let minimal_read: FsReadFileParams =
            serde_json::from_str(r#"{"workspace_id":"ws_1","path":"README.md"}"#)
                .expect("deserialize minimal FsReadFileParams");
        assert_eq!(minimal_read.workspace_id, "ws_1");
        assert_eq!(minimal_read.session_id, None);
        assert_eq!(minimal_read.path, "README.md");
        assert_eq!(minimal_read.max_bytes, None);
        assert!(!minimal_read.include_binary_base64);

        let read_params = FsReadFileParams {
            workspace_id: "ws_1".to_owned(),
            session_id: Some("ses_1".to_owned()),
            path: "src/main.rs".to_owned(),
            max_bytes: Some(2 * 1024 * 1024),
            include_binary_base64: true,
        };
        let decoded_read_params: FsReadFileParams = serde_json::from_str(
            &serde_json::to_string(&read_params).expect("serialize FsReadFileParams"),
        )
        .expect("deserialize FsReadFileParams");
        assert_eq!(decoded_read_params, read_params);

        let read_result = FsReadFileResult {
            resolved_path: "/repo/src/main.rs".to_owned(),
            relative_path: "src/main.rs".to_owned(),
            root_path: "/repo".to_owned(),
            file_name: "main.rs".to_owned(),
            mime_type: Some("text/x-rust".to_owned()),
            byte_length: 42,
            is_binary: false,
            truncated: false,
            content_kind: FsFileContentKind::Utf8Text,
            content: Some("fn main() {}\n".to_owned()),
            data_base64: None,
        };
        let decoded_read_result: FsReadFileResult = serde_json::from_str(
            &serde_json::to_string(&read_result).expect("serialize FsReadFileResult"),
        )
        .expect("deserialize FsReadFileResult");
        assert_eq!(decoded_read_result, read_result);

        let minimal_list: FsListDirParams = serde_json::from_str(r#"{"workspace_id":"ws_1"}"#)
            .expect("deserialize minimal FsListDirParams");
        assert_eq!(minimal_list.workspace_id, "ws_1");
        assert_eq!(minimal_list.session_id, None);
        assert_eq!(minimal_list.path, None);
        assert!(!minimal_list.include_hidden);
        assert_eq!(minimal_list.limit, None);

        let list_params = FsListDirParams {
            workspace_id: "ws_1".to_owned(),
            session_id: Some("ses_1".to_owned()),
            path: Some("src".to_owned()),
            include_hidden: true,
            limit: Some(500),
        };
        let decoded_list_params: FsListDirParams = serde_json::from_str(
            &serde_json::to_string(&list_params).expect("serialize FsListDirParams"),
        )
        .expect("deserialize FsListDirParams");
        assert_eq!(decoded_list_params, list_params);

        let list_result = FsListDirResult {
            root_path: "/repo".to_owned(),
            current_path: "/repo/src".to_owned(),
            relative_path: "src".to_owned(),
            parent_path: Some("/repo".to_owned()),
            entries: vec![FsListDirEntry {
                name: "main.rs".to_owned(),
                path: "/repo/src/main.rs".to_owned(),
                relative_path: "src/main.rs".to_owned(),
                kind: FsBrowseEntryKind::File,
                byte_length: 42,
                is_hidden: false,
            }],
            truncated: false,
        };
        let decoded_list_result: FsListDirResult = serde_json::from_str(
            &serde_json::to_string(&list_result).expect("serialize FsListDirResult"),
        )
        .expect("deserialize FsListDirResult");
        assert_eq!(decoded_list_result, list_result);

        let ts = render_typescript_definitions();
        assert!(
            !ts.contains("bigint"),
            "TS definitions must not contain bigint"
        );
        assert!(
            !ts.contains("Record<symbol, never>"),
            "TS definitions must not contain Record<symbol, never>"
        );
        for type_name in [
            "FsFileContentKind",
            "FsReadFileParams",
            "FsReadFileResult",
            "FsListDirParams",
            "FsListDirEntry",
            "FsListDirResult",
        ] {
            assert!(
                ts.contains(&format!("export type {type_name} =")),
                "missing TS export for {type_name}"
            );
        }
    }

    #[test]
    fn v1_5_rc3使用量ダッシュボード拡張共有契約がラウンドトリップし後方互換とts定義を維持する() {
        for (period, expected) in [
            (UsagePeriod::Last24h, "\"24h\""),
            (UsagePeriod::Last7d, "\"7d\""),
            (UsagePeriod::Last30d, "\"30d\""),
            (UsagePeriod::Last90d, "\"90d\""),
            (UsagePeriod::Today, "\"today\""),
            (UsagePeriod::ThisMonth, "\"this_month\""),
            (UsagePeriod::AllTime, "\"all_time\""),
        ] {
            let json = serde_json::to_string(&period).expect("serialize UsagePeriod");
            assert_eq!(json, expected);
            let decoded: UsagePeriod =
                serde_json::from_str(&json).expect("deserialize UsagePeriod");
            assert_eq!(decoded, period);
        }
        assert_eq!(UsagePeriod::default(), UsagePeriod::Last30d);

        for (kind, expected) in [
            (QuotaWindowMeasureKind::ExactLimit, "\"exact_limit\""),
            (
                QuotaWindowMeasureKind::ObservedWindowOnly,
                "\"observed_window_only\"",
            ),
        ] {
            let json = serde_json::to_string(&kind).expect("serialize QuotaWindowMeasureKind");
            assert_eq!(json, expected);
            let decoded: QuotaWindowMeasureKind =
                serde_json::from_str(&json).expect("deserialize QuotaWindowMeasureKind");
            assert_eq!(decoded, kind);
        }

        // 旧形式 UsageSummaryParams / UsageSummaryResult からの後方互換デシリアライズ
        let legacy_params: UsageSummaryParams = serde_json::from_str(r#"{"workspace_id":"ws_1"}"#)
            .expect("deserialize legacy UsageSummaryParams");
        assert_eq!(legacy_params.period, None);
        assert_eq!(legacy_params.tz_offset_minutes, None);
        assert_eq!(legacy_params.force_refresh, None);

        let legacy_result: UsageSummaryResult = serde_json::from_str(
            r#"{
                "captured_at_ms": 1765700000500,
                "global": {
                    "today": {"turn_count":0,"input_tokens":0,"output_tokens":0,"cached_input_tokens":0,"cache_creation_input_tokens":0,"estimated_cost_usd":0.0,"unpriced_tokens":0},
                    "this_month": {"turn_count":0,"input_tokens":0,"output_tokens":0,"cached_input_tokens":0,"cache_creation_input_tokens":0,"estimated_cost_usd":0.0,"unpriced_tokens":0},
                    "all_time": {"turn_count":0,"input_tokens":0,"output_tokens":0,"cached_input_tokens":0,"cache_creation_input_tokens":0,"estimated_cost_usd":0.0,"unpriced_tokens":0}
                }
            }"#,
        )
        .expect("deserialize legacy UsageSummaryResult");
        assert_eq!(legacy_result.selected_period, UsagePeriod::Last30d);
        assert_eq!(legacy_result.window_totals, UsageWindowTotals::default());
        assert_eq!(legacy_result.cache_savings_microdollars, 0);
        assert!(legacy_result.by_provider.is_empty());
        assert!(legacy_result.by_model.is_empty());
        assert!(legacy_result.daily_series.is_empty());
        assert!(legacy_result.quota_windows.is_empty());

        let params = UsageSummaryParams {
            workspace_id: Some("ws_1".to_owned()),
            session_id: Some("ses_1".to_owned()),
            today_start_ms: None,
            month_start_ms: None,
            period: Some(UsagePeriod::Last7d),
            tz_offset_minutes: Some(-540),
            force_refresh: Some(true),
        };
        let decoded_params: UsageSummaryParams = serde_json::from_str(
            &serde_json::to_string(&params).expect("serialize UsageSummaryParams"),
        )
        .expect("deserialize UsageSummaryParams");
        assert_eq!(decoded_params, params);

        let result = UsageSummaryResult {
            captured_at_ms: 1_765_700_000_900,
            global: UsagePeriodSummary::default(),
            workspace: None,
            active_session: None,
            top_sessions: vec![],
            quota_notes: vec![],
            selected_period: UsagePeriod::Last7d,
            window_totals: UsageWindowTotals {
                session_count: 4,
                turn_count: 18,
                processed_tokens: 150_000,
                cached_input_tokens: 50_000,
                uncached_input_tokens: 40_000,
                cache_creation_input_tokens: 10_000,
                output_tokens: 50_000,
                unpriced_tokens: 0,
                total_cost_microdollars: 1_250_000,
                input_cost_microdollars: 300_000,
                cache_read_cost_microdollars: 50_000,
                cache_write_cost_microdollars: 100_000,
                output_cost_microdollars: 800_000,
                cache_savings_microdollars: 250_000,
            },
            cache_savings_microdollars: 250_000,
            by_provider: vec![UsageProviderBreakdown {
                provider_id: "claude".to_owned(),
                display_name: "Claude".to_owned(),
                session_count: 4,
                processed_tokens: 150_000,
                cost_microdollars: 1_250_000,
                pricing_known: true,
                cost_share_ratio: 1.0,
                token_share_ratio: 1.0,
            }],
            by_model: vec![UsageModelBreakdown {
                provider_id: "claude".to_owned(),
                provider_display_name: "Claude".to_owned(),
                model_id: "claude-sonnet-4-6".to_owned(),
                model_display_name: "Claude Sonnet 4.6".to_owned(),
                session_count: 4,
                processed_tokens: 150_000,
                cost_microdollars: 1_250_000,
                pricing_known: true,
                cost_share_ratio: 1.0,
                token_share_ratio: 1.0,
            }],
            daily_series: vec![UsageDailyPoint {
                date_key: "2026-12-15".to_owned(),
                bucket_start_ms: 1_797_292_800_000,
                total_cost_microdollars: 1_250_000,
                total_processed_tokens: 150_000,
                providers: vec![UsageDailyProviderCell {
                    provider_id: "claude".to_owned(),
                    cost_microdollars: 1_250_000,
                    processed_tokens: 150_000,
                }],
            }],
            quota_windows: vec![
                UsageQuotaWindow {
                    provider_id: "nexum-harness".to_owned(),
                    provider_display_name: "Nexum Harness".to_owned(),
                    window_id: "harness_cost".to_owned(),
                    window_label: "Harness Budget".to_owned(),
                    measure_kind: QuotaWindowMeasureKind::ExactLimit,
                    remaining_percent: Some(75.0),
                    used_percent: Some(25.0),
                    source_kind: Some(QuotaWindowSourceKind::HarnessBudget),
                    used_value: 250_000,
                    limit_value: Some(1_000_000),
                    value_unit: "microdollars".to_owned(),
                    resets_at_ms: None,
                },
                UsageQuotaWindow {
                    provider_id: "claude".to_owned(),
                    provider_display_name: "Claude".to_owned(),
                    window_id: "5h".to_owned(),
                    window_label: "Session (5h)".to_owned(),
                    measure_kind: QuotaWindowMeasureKind::ObservedWindowOnly,
                    remaining_percent: None,
                    used_percent: None,
                    source_kind: Some(QuotaWindowSourceKind::ObservedFallback),
                    used_value: 150_000,
                    limit_value: None,
                    value_unit: "tokens".to_owned(),
                    resets_at_ms: Some(1_797_310_800_000),
                },
            ],
        };
        let decoded_result: UsageSummaryResult = serde_json::from_str(
            &serde_json::to_string(&result).expect("serialize UsageSummaryResult"),
        )
        .expect("deserialize UsageSummaryResult");
        assert_eq!(decoded_result, result);

        let ts = render_typescript_definitions();
        assert!(
            !ts.contains("bigint"),
            "TS definitions must not contain bigint"
        );
        assert!(
            !ts.contains("Record<symbol, never>"),
            "TS definitions must not contain Record<symbol, never>"
        );
        for type_name in [
            "UsagePeriod",
            "UsageWindowTotals",
            "UsageProviderBreakdown",
            "UsageModelBreakdown",
            "UsageDailyProviderCell",
            "UsageDailyPoint",
            "QuotaWindowMeasureKind",
            "QuotaWindowSourceKind",
            "PermissionMode",
            "UsageQuotaWindow",
        ] {
            assert!(
                ts.contains(&format!("export type {type_name} =")),
                "missing TS export for {type_name}"
            );
        }
    }

    #[test]
    fn rc4共有契約の後方互換デシリアライズとラウンドトリップが成立する() {
        // PermissionMode の変換・フォールバック検証
        for (mode, expected_str) in [
            (PermissionMode::ApprovalRequired, "approval_required"),
            (PermissionMode::AutoEdit, "auto_edit"),
            (PermissionMode::Auto, "auto"),
            (PermissionMode::FullAccess, "full_access"),
            (PermissionMode::Plan, "plan"),
        ] {
            assert_eq!(mode.as_str(), expected_str);
            assert_eq!(PermissionMode::from_db_str(expected_str), mode);
            let encoded = serde_json::to_string(&mode).expect("serialize PermissionMode");
            assert_eq!(encoded, format!("\"{expected_str}\""));
            let decoded: PermissionMode =
                serde_json::from_str(&encoded).expect("deserialize PermissionMode");
            assert_eq!(decoded, mode);
        }
        assert_eq!(
            PermissionMode::from_db_str("unknown_mode"),
            PermissionMode::ApprovalRequired
        );
        assert_eq!(PermissionMode::default(), PermissionMode::ApprovalRequired);

        // QuotaWindowSourceKind のラウンドトリップ検証
        for (kind, expected_json) in [
            (
                QuotaWindowSourceKind::OfficialTelemetry,
                "\"official_telemetry\"",
            ),
            (QuotaWindowSourceKind::HarnessBudget, "\"harness_budget\""),
            (
                QuotaWindowSourceKind::ObservedFallback,
                "\"observed_fallback\"",
            ),
        ] {
            let encoded = serde_json::to_string(&kind).expect("serialize QuotaWindowSourceKind");
            assert_eq!(encoded, expected_json);
            let decoded: QuotaWindowSourceKind =
                serde_json::from_str(&encoded).expect("deserialize QuotaWindowSourceKind");
            assert_eq!(decoded, kind);
        }

        // 旧 v1.4/RC3 JSON からの後方互換デシリアライズ
        let legacy_ws: WorkspaceRecord = serde_json::from_str(
            r#"{
                "workspace_id": "ws-1",
                "name": "Demo",
                "root_path": "/workspace/demo",
                "is_git_repo": true,
                "created_at_ms": 1000,
                "updated_at_ms": 2000
            }"#,
        )
        .expect("legacy WorkspaceRecord");
        assert_eq!(legacy_ws.is_scratch, None);
        assert!(!legacy_ws.is_scratch_workspace());

        let legacy_ws_create: WorkspaceCreateParams =
            serde_json::from_str(r#"{"name": "Scratch"}"#).expect("legacy WorkspaceCreateParams");
        assert_eq!(legacy_ws_create.root_path, "");
        assert_eq!(legacy_ws_create.is_scratch, None);

        let legacy_session: SessionSummary = serde_json::from_str(
            r#"{
                "session_id": "s-1",
                "workspace_id": "ws-1",
                "driver_id": "mock",
                "title": "Legacy",
                "status": "idle",
                "target": {"kind": "local", "working_dir": "/workspace/demo"},
                "created_at_ms": 1000,
                "updated_at_ms": 2000
            }"#,
        )
        .expect("legacy SessionSummary");
        assert_eq!(legacy_session.permission_mode, None);
        assert_eq!(
            legacy_session.effective_permission_mode(),
            PermissionMode::ApprovalRequired
        );

        let legacy_create_with_ws: SessionCreateParams =
            serde_json::from_str(r#"{"workspace_id": "ws-1", "driver_id": "mock"}"#)
                .expect("legacy SessionCreateParams with workspace_id");
        assert_eq!(legacy_create_with_ws.workspace_id.as_deref(), Some("ws-1"));
        assert_eq!(legacy_create_with_ws.permission_mode, None);

        let scratch_create: SessionCreateParams =
            serde_json::from_str(r#"{"driver_id": "mock", "permission_mode": "auto_edit"}"#)
                .expect("scratch SessionCreateParams");
        assert_eq!(scratch_create.workspace_id, None);
        assert_eq!(
            scratch_create.permission_mode,
            Some(PermissionMode::AutoEdit)
        );

        let legacy_update: SessionUpdateParams =
            serde_json::from_str(r#"{"session_id": "s-1", "title": "Renamed"}"#)
                .expect("legacy SessionUpdateParams");
        assert_eq!(legacy_update.update_permission_mode, None);
        assert_eq!(legacy_update.permission_mode, None);

        let perm_update: SessionUpdateParams = serde_json::from_str(
            r#"{"session_id": "s-1", "update_permission_mode": true, "permission_mode": "plan"}"#,
        )
        .expect("permission_mode SessionUpdateParams");
        assert_eq!(perm_update.update_permission_mode, Some(true));
        assert_eq!(perm_update.permission_mode, Some(PermissionMode::Plan));

        let legacy_turn: DriverTurnInput =
            serde_json::from_str(r#"{"turn_id": "t-1", "prompt": "hello"}"#)
                .expect("legacy DriverTurnInput");
        assert_eq!(
            legacy_turn.permission_mode,
            PermissionMode::ApprovalRequired
        );

        let legacy_pty_create: PtyCreateParams =
            serde_json::from_str(r#"{"workspace_id": "ws-1", "cols": 80, "rows": 24}"#)
                .expect("legacy PtyCreateParams");
        assert_eq!(legacy_pty_create.session_id, None);

        let legacy_pty_info: PtyInfo = serde_json::from_str(
            r#"{
                "pty_id": "pty-1",
                "workspace_id": "ws-1",
                "cwd": "/workspace/demo",
                "shell": "sh",
                "cols": 80,
                "rows": 24,
                "alive": true,
                "created_at_ms": 1000
            }"#,
        )
        .expect("legacy PtyInfo");
        assert_eq!(legacy_pty_info.session_id, None);

        let legacy_quota: UsageQuotaWindow = serde_json::from_str(
            r#"{
                "provider_id": "claude",
                "provider_display_name": "Claude",
                "window_id": "5h",
                "window_label": "5h",
                "measure_kind": "observed_window_only",
                "used_value": 100,
                "value_unit": "tokens"
            }"#,
        )
        .expect("legacy UsageQuotaWindow");
        assert_eq!(legacy_quota.used_percent, None);
        assert_eq!(legacy_quota.source_kind, None);

        // 新フィールド指定時のラウンドトリップ
        let new_ws = WorkspaceRecord {
            is_scratch: Some(true),
            ..legacy_ws
        };
        let rt_ws: WorkspaceRecord =
            serde_json::from_str(&serde_json::to_string(&new_ws).expect("ser ws")).expect("de ws");
        assert_eq!(rt_ws, new_ws);
        assert!(rt_ws.is_scratch_workspace());

        let new_session = SessionSummary {
            permission_mode: Some(PermissionMode::FullAccess),
            ..legacy_session
        };
        let rt_session: SessionSummary =
            serde_json::from_str(&serde_json::to_string(&new_session).expect("ser session"))
                .expect("de session");
        assert_eq!(rt_session, new_session);
        assert_eq!(
            rt_session.effective_permission_mode(),
            PermissionMode::FullAccess
        );

        let new_pty = PtyInfo {
            session_id: Some("s-1".to_owned()),
            ..legacy_pty_info
        };
        let rt_pty: PtyInfo =
            serde_json::from_str(&serde_json::to_string(&new_pty).expect("ser pty"))
                .expect("de pty");
        assert_eq!(rt_pty, new_pty);
    }

    #[test]
    fn attention_agent_taskとcreate_task契約がラウンドトリップしts定義へ出力される() {
        let params = AttentionCreateTaskParams {
            session_id: "ses_1".to_owned(),
            title: "リリース前の最終確認".to_owned(),
            description: Some("変更差分を確認してください".to_owned()),
            options: Some(vec![AttentionOption {
                option_id: "acknowledge".to_owned(),
                label: "確認済み".to_owned(),
                description: None,
                tone: AttentionOptionTone::ApproveOnce,
            }]),
            turn_id: Some("turn_1".to_owned()),
        };
        let encoded = serde_json::to_string(&params).expect("serialize AttentionCreateTaskParams");
        let decoded: AttentionCreateTaskParams =
            serde_json::from_str(&encoded).expect("deserialize AttentionCreateTaskParams");
        assert_eq!(decoded, params);

        let kind_json =
            serde_json::to_string(&AttentionKind::AgentTask).expect("serialize AgentTask");
        assert_eq!(kind_json, "\"agent_task\"");
        let kind_rt: AttentionKind =
            serde_json::from_str(&kind_json).expect("deserialize AgentTask");
        assert_eq!(kind_rt, AttentionKind::AgentTask);

        let ts = render_typescript_definitions();
        assert!(ts.contains("\"agent_task\""));
        assert!(ts.contains("AttentionCreateTaskParams"));
        assert!(ts.contains("AttentionCreateTaskResult"));
        assert!(ts.contains("\"inbox_task\""));
    }

    #[test]
    fn session_steer契約と後方互換フィールドがラウンドトリップしts定義へ出力される() {
        assert_eq!(rpc_methods::SESSION_STEER, "session.steer");

        let legacy_caps: DriverCapabilities = serde_json::from_str(
            r#"{
                "supports_streaming": true,
                "supports_native_resume": false,
                "supports_fork_session": false,
                "supports_cancel": true,
                "supports_remote_target": false,
                "auth_layer": "mock"
            }"#,
        )
        .expect("legacy DriverCapabilities");
        assert!(!legacy_caps.supports_mid_turn_steer);

        let legacy_turn: DriverTurnInput =
            serde_json::from_str(r#"{"turn_id": "t-1", "prompt": "hi"}"#)
                .expect("legacy DriverTurnInput");
        assert!(legacy_turn.attachments.is_empty());
        let encoded_turn = serde_json::to_string(&legacy_turn).expect("serialize DriverTurnInput");
        assert!(!encoded_turn.contains("attachments"));

        let steer_params = SessionSteerParams {
            session_id: "ses_steer_1".to_owned(),
            prompt: "途中で方針変更".to_owned(),
            attachments: Some(vec![PromptAttachmentInput::HostPath {
                path: "README.md".to_owned(),
                kind: PromptAttachmentKind::TextFile,
            }]),
            reasoning_effort: Some("high".to_owned()),
        };
        let encoded_params =
            serde_json::to_string(&steer_params).expect("serialize SessionSteerParams");
        let decoded_params: SessionSteerParams =
            serde_json::from_str(&encoded_params).expect("deserialize SessionSteerParams");
        assert_eq!(decoded_params, steer_params);

        for (delivery, expected_json) in [
            (SessionSteerDelivery::Steered, "\"steered\""),
            (SessionSteerDelivery::StartedNewTurn, "\"started_new_turn\""),
        ] {
            let s = serde_json::to_string(&delivery).expect("serialize SessionSteerDelivery");
            assert_eq!(s, expected_json);
            let res = SessionSteerResult {
                turn_id: "turn_steer_1".to_owned(),
                accepted_seq_id: 42,
                delivery,
            };
            let rt: SessionSteerResult = serde_json::from_str(
                &serde_json::to_string(&res).expect("serialize SessionSteerResult"),
            )
            .expect("deserialize SessionSteerResult");
            assert_eq!(rt, res);
        }

        let ts = render_typescript_definitions();
        for type_name in [
            "SessionSteerParams",
            "SessionSteerDelivery",
            "SessionSteerResult",
        ] {
            assert!(
                ts.contains(&format!("export type {type_name} =")),
                "missing TS export for {type_name}"
            );
        }
    }
}
