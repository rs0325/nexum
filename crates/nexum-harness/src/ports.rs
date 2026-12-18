//! `nexum-harness` 内部境界契約（Wave 2 並列実装・Wave 3 統合のための安定ポート）。

use async_trait::async_trait;
use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionOption, ErrorCode, HookEventKind, HookSpec,
    ModelRouteSpec,
};
use nexum_core::driver::DriverError;
use nexum_core::secrets::SecretStoreError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// `nexum-harness` 共通エラー型。
#[derive(Debug, Error)]
pub enum HarnessError {
    #[error("invalid harness config: {0}")]
    InvalidConfig(String),
    #[error("invalid workflow DAG: {0}")]
    InvalidWorkflowDag(String),
    #[error("auth boundary violation: {0}")]
    AuthBoundaryViolation(String),
    #[error("secret store unavailable: {0}")]
    SecretStoreUnavailable(String),
    #[error("secret not configured for provider: {0}")]
    SecretNotConfigured(String),
    #[error("path denied: {0}")]
    PathDenied(String),
    #[error("unsupported execution target: {0}")]
    UnsupportedTarget(String),
    #[error("lease fencing rejected: {0}")]
    LeaseFencingRejected(String),
    #[error("hook execution failed: {0}")]
    HookExecutionFailed(String),
    #[error("tool execution failed: {0}")]
    ToolExecutionFailed(String),
    #[error("MCP error: {0}")]
    McpError(String),
    #[error("LLM error: {0}")]
    LlmError(String),
    #[error("operation cancelled")]
    Cancelled,
    #[error("I/O error: {0}")]
    Io(String),
    #[error("internal harness error: {0}")]
    Internal(String),
}

impl HarnessError {
    /// JSON-RPC の構造化エラーコードへ写像する。
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidConfig(_) => ErrorCode::InvalidHarnessConfig,
            Self::InvalidWorkflowDag(_) => ErrorCode::InvalidWorkflowDag,
            Self::AuthBoundaryViolation(_) => ErrorCode::AuthBoundaryViolation,
            Self::SecretStoreUnavailable(_) => ErrorCode::SecretStoreUnavailable,
            Self::SecretNotConfigured(_) => ErrorCode::SecretNotConfigured,
            Self::PathDenied(_) => ErrorCode::PathDenied,
            Self::UnsupportedTarget(_) => ErrorCode::UnsupportedTarget,
            Self::LeaseFencingRejected(_) => ErrorCode::LeaseFencingRejected,
            Self::HookExecutionFailed(_) => ErrorCode::HookExecutionFailed,
            Self::ToolExecutionFailed(_)
            | Self::McpError(_)
            | Self::LlmError(_)
            | Self::Cancelled
            | Self::Io(_)
            | Self::Internal(_) => ErrorCode::InternalError,
        }
    }
}

impl From<SecretStoreError> for HarnessError {
    fn from(err: SecretStoreError) -> Self {
        match err {
            SecretStoreError::BackendUnavailable(msg) => Self::SecretStoreUnavailable(msg),
            SecretStoreError::NotFound(msg) => Self::SecretNotConfigured(msg),
            SecretStoreError::InvalidProviderId(msg) => Self::InvalidConfig(msg),
            SecretStoreError::Internal(msg) => Self::Internal(msg),
        }
    }
}

impl From<HarnessError> for DriverError {
    fn from(err: HarnessError) -> Self {
        match err {
            HarnessError::UnsupportedTarget(msg) => Self::UnsupportedTarget(msg),
            HarnessError::Cancelled => Self::Cancelled,
            HarnessError::Io(msg) => Self::Io(msg),
            HarnessError::SecretStoreUnavailable(_)
            | HarnessError::SecretNotConfigured(_)
            | HarnessError::InvalidConfig(_)
            | HarnessError::InvalidWorkflowDag(_)
            | HarnessError::AuthBoundaryViolation(_)
            | HarnessError::HookExecutionFailed(_)
            | HarnessError::PathDenied(_)
            | HarnessError::LeaseFencingRejected(_) => {
                let code = err.error_code();
                DriverError::Coded {
                    code,
                    message: err.to_string(),
                }
            }
            HarnessError::ToolExecutionFailed(msg)
            | HarnessError::McpError(msg)
            | HarnessError::LlmError(msg) => Self::ProtocolError(msg),
            HarnessError::Internal(msg) => Self::Internal(msg),
        }
    }
}

/// 会話メッセージロール。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

/// モデルへ渡す単一ツールスキーマ定義。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// モデルから要求されたツール呼び出し。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub tool_name: String,
    pub arguments_json: String,
}

/// ツール実行結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecutionOutput {
    pub call_id: String,
    pub tool_name: String,
    pub content: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// 会話履歴の 1 メッセージ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// LLM トークン使用量・推定コスト。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LlmTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_cost_usd: f64,
}

/// LLM ストリーミング差分イベント。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LlmStreamDelta {
    ThoughtDelta { delta: String },
    TextDelta { delta: String },
    ToolCallRequested { call: ToolCallRequest },
    Usage { usage: LlmTokenUsage },
    Done,
}

/// キャッシュトークン内訳を含む拡張 LLM ストリーミング差分イベント（既存 `LlmStreamDelta` と後方互換）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LlmDetailedStreamDelta {
    Base(LlmStreamDelta),
    UsageDetailed {
        usage: LlmTokenUsage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cached_input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation_input_tokens: Option<u64>,
    },
}

/// LLM チャット呼び出し入力。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmChatRequest {
    pub route: ModelRouteSpec,
    pub system_prompt: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

/// ライフサイクルフックへ標準入力 JSON で渡すペイロード。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookInput {
    pub event: HookEventKind,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub payload: Value,
}

/// フック実行アクション種別。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookAction {
    #[default]
    Continue,
    Reject,
    Modify,
}

/// フック実行結果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookOutcome {
    #[serde(default)]
    pub action: HookAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_payload: Option<Value>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
}

/// Attention Queue への問い合わせ要求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionRequest {
    pub turn_id: String,
    pub kind: AttentionKind,
    pub title: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_json: Option<String>,
    #[serde(default)]
    pub options: Vec<AttentionOption>,
}

/// サブエージェント起動要求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentSpawnRequest {
    pub role: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// サブエージェント実行結果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentSpawnResult {
    pub child_session_id: String,
    pub summary: String,
}

/// `structured_summary` コンパクション用の要約生成ポート。
#[async_trait]
pub trait SummaryGenerator: Send + Sync {
    async fn summarize(
        &self,
        summary_prompt: &str,
        messages: &[ChatMessage],
        route: &ModelRouteSpec,
    ) -> Result<(String, LlmTokenUsage), HarnessError>;
}

/// `ask_user` / `inbox_task` / 承認ゲート / 予算ゲートから Attention Queue へ接続するポート。
#[async_trait]
pub trait AttentionBridge: Send + Sync {
    async fn request_attention(
        &self,
        request: AttentionRequest,
    ) -> Result<AttentionDecision, HarnessError>;

    /// ユーザーの応答を待たずに Attention Queue へ項目を非同期起票する（`inbox_task` 非ブロッキング用）。
    async fn post_attention(&self, _request: AttentionRequest) -> Result<String, HarnessError> {
        Err(HarnessError::ToolExecutionFailed(
            "non-blocking post_attention is not supported by this attention bridge".to_owned(),
        ))
    }
}

/// `subagent_spawn` ツールから子セッションを生成するポート。
#[async_trait]
pub trait SubagentSpawner: Send + Sync {
    async fn spawn_subagent(
        &self,
        request: SubagentSpawnRequest,
    ) -> Result<SubagentSpawnResult, HarnessError>;
}

/// ネイティブツール実行ポート。
#[async_trait]
pub trait ToolExecutor: Send + Sync {
    async fn list_tools(&self) -> Vec<ToolDefinition>;
    async fn execute_tool(
        &self,
        call: ToolCallRequest,
    ) -> Result<ToolExecutionOutput, HarnessError>;
}

/// `rmcp` MCP クライアントブリッジポート。
#[async_trait]
pub trait McpToolBridge: Send + Sync {
    async fn list_mcp_tools(&self) -> Result<Vec<ToolDefinition>, HarnessError>;
    async fn call_mcp_tool(
        &self,
        server_id: &str,
        tool_name: &str,
        call_id: &str,
        arguments: Value,
    ) -> Result<ToolExecutionOutput, HarnessError>;
}

/// 6 ライフサイクルフック実行ポート。
#[async_trait]
pub trait HookExecutor: Send + Sync {
    async fn run_hook(
        &self,
        spec: &HookSpec,
        input: &HookInput,
    ) -> Result<HookOutcome, HarnessError>;
}

/// 内蔵 MCP ツール（例: `nexum_db_schema`, `nexum_db_query`）をハーネスから透過呼び出しするブリッジポート。
#[async_trait]
pub trait BuiltinMcpToolBridge: Send + Sync {
    /// 公開する内蔵 MCP ツール定義一覧を返す。
    fn tool_definitions(&self) -> Vec<ToolDefinition>;

    /// 指定ツール名がこのブリッジの担当対象かを返す。
    fn handles_tool(&self, tool_name: &str) -> bool;

    /// 内蔵 MCP ツールを実行する。
    async fn call_tool(
        &self,
        tool_name: &str,
        call_id: &str,
        arguments: Value,
        session_id: Option<&str>,
    ) -> Result<ToolExecutionOutput, HarnessError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portsトレイトがオブジェクト安全かつsend_syncを満たす() {
        fn assert_object_safe<T: ?Sized + Send + Sync>() {}
        assert_object_safe::<dyn SummaryGenerator>();
        assert_object_safe::<dyn AttentionBridge>();
        assert_object_safe::<dyn SubagentSpawner>();
        assert_object_safe::<dyn ToolExecutor>();
        assert_object_safe::<dyn McpToolBridge>();
        assert_object_safe::<dyn HookExecutor>();
    }

    #[test]
    fn harness_errorが適切なerror_codeとdriver_errorへ変換される() {
        assert_eq!(
            HarnessError::InvalidConfig("bad".to_owned()).error_code(),
            ErrorCode::InvalidHarnessConfig
        );
        assert_eq!(
            HarnessError::InvalidWorkflowDag("cycle".to_owned()).error_code(),
            ErrorCode::InvalidWorkflowDag
        );
        assert_eq!(
            HarnessError::AuthBoundaryViolation("mix".to_owned()).error_code(),
            ErrorCode::AuthBoundaryViolation
        );
        assert_eq!(
            HarnessError::SecretNotConfigured("openai".to_owned()).error_code(),
            ErrorCode::SecretNotConfigured
        );
        assert_eq!(
            HarnessError::HookExecutionFailed("timeout".to_owned()).error_code(),
            ErrorCode::HookExecutionFailed
        );

        let driver_err: DriverError = HarnessError::UnsupportedTarget("ssh".to_owned()).into();
        assert_eq!(driver_err.error_code(), ErrorCode::UnsupportedTarget);
    }

    #[test]
    fn m3エラーコードがdriver_error変換後も保持される() {
        let cases = [
            (
                HarnessError::SecretStoreUnavailable("keyring locked".to_owned()),
                ErrorCode::SecretStoreUnavailable,
            ),
            (
                HarnessError::SecretNotConfigured("openai".to_owned()),
                ErrorCode::SecretNotConfigured,
            ),
            (
                HarnessError::InvalidConfig("bad toml".to_owned()),
                ErrorCode::InvalidHarnessConfig,
            ),
            (
                HarnessError::InvalidWorkflowDag("cycle detected".to_owned()),
                ErrorCode::InvalidWorkflowDag,
            ),
            (
                HarnessError::AuthBoundaryViolation("plan cli mix".to_owned()),
                ErrorCode::AuthBoundaryViolation,
            ),
            (
                HarnessError::HookExecutionFailed("exit 1".to_owned()),
                ErrorCode::HookExecutionFailed,
            ),
            (
                HarnessError::PathDenied("../secret".to_owned()),
                ErrorCode::PathDenied,
            ),
        ];

        for (harness_err, expected_code) in cases {
            let expected_msg = harness_err.to_string();
            let driver_err = DriverError::from(harness_err);
            assert_eq!(driver_err.error_code(), expected_code);
            assert_eq!(driver_err.to_string(), expected_msg);
        }
    }
}
