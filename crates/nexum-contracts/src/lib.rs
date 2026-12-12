//! Nexum 共有 RPC / イベント / 稼働情報契約。
//!
//! 本クレートは Rust と TypeScript (`packages/rpc-types`) の単一正本です。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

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
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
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
    pub root_path: String,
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

/// ドライバーへのターン入力契約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DriverTurnInput {
    pub turn_id: String,
    pub prompt: String,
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
    pub last_error: Option<String>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// `session.list` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
}

/// `session.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionListResult {
    pub sessions: Vec<SessionSummary>,
}

/// `session.create` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCreateParams {
    pub workspace_id: String,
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
}

/// `session.send_turn` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSendTurnParams {
    pub session_id: String,
    pub prompt: String,
}

/// `session.send_turn` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionSendTurnResult {
    pub turn_id: String,
    #[ts(type = "number")]
    pub accepted_seq_id: u64,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
}

/// `session.events` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionEventsResult {
    pub events: Vec<PersistedSessionEvent>,
    pub has_more: bool,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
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
    PtyUpdated {
        pty: PtyInfo,
    },
    PtyExited {
        pty_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        exit_code: Option<i32>,
    },
}

/// WebSocket サーバー配信封筒型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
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
        SessionStatus::decl(&config),
        TurnStopReason::decl(&config),
        DriverTurnInput::decl(&config),
        SessionSummary::decl(&config),
        SessionListParams::decl(&config),
        SessionListResult::decl(&config),
        SessionCreateParams::decl(&config),
        SessionSendTurnParams::decl(&config),
        SessionSendTurnResult::decl(&config),
        SessionCancelTurnParams::decl(&config),
        SessionCancelTurnResult::decl(&config),
        SessionStopParams::decl(&config),
        SessionStopResult::decl(&config),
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
        DaemonEvent::decl(&config),
        WsServerEnvelope::decl(&config),
        NexumBootstrapConfig::decl(&config),
        DaemonRuntimeInfo::decl(&config),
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
    }
}
