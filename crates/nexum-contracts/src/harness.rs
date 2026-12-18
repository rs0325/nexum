//! M3 内蔵ハーネス 7 軸設定・プロバイダキー管理・ステージ DAG ワークフロー・コンパクション契約。

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// M3 新規 JSON-RPC 14 メソッド定数。
pub mod rpc_methods {
    pub const HARNESS_LIST: &str = "harness.list";
    pub const HARNESS_GET: &str = "harness.get";
    pub const HARNESS_SAVE: &str = "harness.save";
    pub const HARNESS_DELETE: &str = "harness.delete";
    pub const HARNESS_INSPECT_PROMPT: &str = "harness.inspect_prompt";

    pub const SECRET_SET_PROVIDER_KEY: &str = "secret.set_provider_key";
    pub const SECRET_LIST_PROVIDER_KEYS: &str = "secret.list_provider_keys";
    pub const SECRET_DELETE_PROVIDER_KEY: &str = "secret.delete_provider_key";

    pub const WORKFLOW_RUN: &str = "workflow.run";
    pub const WORKFLOW_STATUS: &str = "workflow.status";
    pub const WORKFLOW_LIST: &str = "workflow.list";
    pub const WORKFLOW_CANCEL: &str = "workflow.cancel";

    pub const SESSION_COMPACT: &str = "session.compact";
    pub const SESSION_COMPACTIONS: &str = "session.compactions";
}

fn default_harness_schema_version() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

fn default_max_tool_output_bytes() -> u64 {
    32_768
}

fn default_max_tool_output_lines() -> u32 {
    400
}

fn default_auto_compact_threshold_tokens() -> u64 {
    80_000
}

fn default_keep_recent_turns() -> u32 {
    6
}

fn default_mcp_startup_timeout_ms() -> u64 {
    10_000
}

fn default_mcp_call_timeout_ms() -> u64 {
    30_000
}

fn default_builtin_tools() -> Vec<BuiltinToolKind> {
    vec![
        BuiltinToolKind::FsRead,
        BuiltinToolKind::FsEdit,
        BuiltinToolKind::FsList,
        BuiltinToolKind::CodeSearch,
        BuiltinToolKind::ShellExec,
        BuiltinToolKind::AskUser,
        BuiltinToolKind::SubagentSpawn,
        BuiltinToolKind::InboxTask,
    ]
}

fn default_mcp_allow() -> Vec<String> {
    vec!["*".to_owned()]
}

fn default_hook_timeout_ms() -> u64 {
    30_000
}

fn default_hook_max_output_bytes() -> u64 {
    65_536
}

fn default_max_stop_check_retries() -> u32 {
    3
}

/// ハーネス定義のスコープ（組み込みプリセット / ワークスペース固有）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum HarnessScope {
    Builtin,
    Workspace,
}

/// ハーネス一覧表示用の軽量サマリ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HarnessSummary {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub scope: HarnessScope,
    pub has_workflow: bool,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub updated_at_ms: Option<u64>,
}

/// 7 軸すべてを単一正本として表現するハーネス設定契約。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct HarnessConfig {
    #[serde(default = "default_harness_schema_version")]
    pub schema_version: u32,
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub prompt: PromptAxisConfig,
    #[serde(default)]
    pub context: ContextAxisConfig,
    #[serde(default)]
    pub tools: ToolsAxisConfig,
    #[serde(default)]
    pub policy: PolicyAxisConfig,
    #[serde(default)]
    pub hooks: HooksAxisConfig,
    #[serde(default)]
    pub models: ModelsAxisConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workflow: Option<WorkflowAxisConfig>,
}

/// 軸 1: 役割別プロンプト上書き設定。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RolePromptOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub system_replace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub system_append: Option<String>,
}

/// 軸 1: プロンプト合成設定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PromptAxisConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub base_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub base_prompt_file: Option<String>,
    #[serde(default = "default_true")]
    pub autoload_agents_md: bool,
    #[serde(default)]
    pub workspace_rules_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_rules_text: Option<String>,
    #[serde(default = "default_true")]
    pub include_environment_facts: bool,
    #[serde(default)]
    #[ts(type = "Record<string, RolePromptOverride>")]
    pub roles: BTreeMap<String, RolePromptOverride>,
}

impl Default for PromptAxisConfig {
    fn default() -> Self {
        Self {
            base_prompt: None,
            base_prompt_file: None,
            autoload_agents_md: true,
            workspace_rules_files: Vec::new(),
            workspace_rules_text: None,
            include_environment_facts: true,
            roles: BTreeMap::new(),
        }
    }
}

/// Prompt Inspector が返す 5 層セクション種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum PromptSectionKind {
    Base,
    GlobalRules,
    WorkspaceRules,
    EnvironmentFacts,
    RoleOverride,
}

/// Prompt Inspector の単一セクションプレビュー。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PromptSectionPreview {
    pub kind: PromptSectionKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_path: Option<String>,
    pub content: String,
    #[ts(type = "number")]
    pub char_count: u64,
    #[ts(type = "number")]
    pub estimated_tokens: u64,
}

/// 軸 2: コンテキスト圧縮戦略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStrategy {
    SlidingWindow,
    #[default]
    StructuredSummary,
}

/// 軸 2: コンテキスト管理・スクラッチ退避・圧縮設定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ContextAxisConfig {
    #[serde(default = "default_max_tool_output_bytes")]
    #[ts(type = "number")]
    pub max_tool_output_bytes: u64,
    #[serde(default = "default_max_tool_output_lines")]
    pub max_tool_output_lines: u32,
    #[serde(default = "default_true")]
    pub scratch_offload_enabled: bool,
    #[serde(default = "default_auto_compact_threshold_tokens")]
    #[ts(type = "number")]
    pub auto_compact_threshold_tokens: u64,
    #[serde(default)]
    pub strategy: CompactionStrategy,
    #[serde(default = "default_keep_recent_turns")]
    pub keep_recent_turns: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub summary_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub summary_prompt_file: Option<String>,
    #[serde(default)]
    pub pinned_files: Vec<String>,
}

impl Default for ContextAxisConfig {
    fn default() -> Self {
        Self {
            max_tool_output_bytes: default_max_tool_output_bytes(),
            max_tool_output_lines: default_max_tool_output_lines(),
            scratch_offload_enabled: true,
            auto_compact_threshold_tokens: default_auto_compact_threshold_tokens(),
            strategy: CompactionStrategy::StructuredSummary,
            keep_recent_turns: default_keep_recent_turns(),
            summary_prompt: None,
            summary_prompt_file: None,
            pinned_files: Vec::new(),
        }
    }
}

/// ワークスペース外スクラッチ領域へ退避したツール出力参照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ScratchFileRef {
    pub call_id: String,
    pub tool_name: String,
    pub relative_path: String,
    #[ts(type = "number")]
    pub byte_len: u64,
    pub line_count: u32,
}

/// コンパクション実行トリガー種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTriggerKind {
    AutoThreshold,
    Manual,
}

/// セッションコンパクション履歴レコード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCompactionRecord {
    pub compaction_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub turn_id: Option<String>,
    pub trigger_kind: CompactionTriggerKind,
    pub strategy: CompactionStrategy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub compactor_model: Option<String>,
    #[ts(type = "number")]
    pub tokens_before: u64,
    #[ts(type = "number")]
    pub tokens_after: u64,
    pub evicted_messages_count: u32,
    #[serde(default)]
    pub pinned_files: Vec<String>,
    #[serde(default)]
    pub scratch_files: Vec<ScratchFileRef>,
    pub summary_text: String,
    #[ts(type = "number")]
    pub seq_id: u64,
    #[ts(type = "number")]
    pub created_at_ms: u64,
}

/// 軸 3a: 組み込みネイティブツール種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinToolKind {
    FsRead,
    FsEdit,
    FsList,
    CodeSearch,
    ShellExec,
    AskUser,
    SubagentSpawn,
    InboxTask,
}

/// 軸 3b: MCP サーバー通信トランスポート設定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        #[ts(type = "Record<string, string>")]
        env: BTreeMap<String, String>,
    },
    StreamableHttp {
        url: String,
        #[serde(default)]
        #[ts(type = "Record<string, string>")]
        headers: BTreeMap<String, String>,
    },
}

/// 軸 3b: MCP サーバー定義。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct McpServerConfig {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub transport: McpTransportConfig,
    #[serde(default = "default_mcp_startup_timeout_ms")]
    #[ts(type = "number")]
    pub startup_timeout_ms: u64,
    #[serde(default = "default_mcp_call_timeout_ms")]
    #[ts(type = "number")]
    pub call_timeout_ms: u64,
}

/// 軸 3: 役割別ツール許可・拒否上書き。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RoleToolsOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub builtin: Option<Vec<BuiltinToolKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mcp_allow: Option<Vec<String>>,
    #[serde(default)]
    pub mcp_deny: Vec<String>,
}

/// 軸 3: ツールおよび MCP 設定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ToolsAxisConfig {
    #[serde(default = "default_builtin_tools")]
    pub builtin: Vec<BuiltinToolKind>,
    #[serde(default = "default_mcp_allow")]
    pub mcp_allow: Vec<String>,
    #[serde(default)]
    pub mcp_deny: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    #[ts(type = "Record<string, RoleToolsOverride>")]
    pub roles: BTreeMap<String, RoleToolsOverride>,
}

impl Default for ToolsAxisConfig {
    fn default() -> Self {
        Self {
            builtin: default_builtin_tools(),
            mcp_allow: default_mcp_allow(),
            mcp_deny: Vec::new(),
            mcp_servers: Vec::new(),
            roles: BTreeMap::new(),
        }
    }
}

/// 軸 4: ポリシー評価対象の実行ターゲット種別。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum PolicyTargetKind {
    #[default]
    Any,
    Local,
    SshLease,
}

/// 軸 4: ポリシー評価結果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow,
    #[default]
    Ask,
    Deny,
}

/// 軸 4: 予算サーキットブレーカー設定。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
pub struct BudgetPolicyConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub max_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub max_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub max_cost_usd: Option<f64>,
}

/// 軸 4: 単一承認ポリシールール。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct PolicyRule {
    pub tool: String,
    #[serde(default)]
    pub target_kind: PolicyTargetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub path_glob: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub command_regex: Option<String>,
    pub decision: PolicyDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reason: Option<String>,
}

/// 軸 4: 承認ポリシー・予算設定。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
pub struct PolicyAxisConfig {
    #[serde(default)]
    pub default_decision: PolicyDecision,
    #[serde(default)]
    pub budget: BudgetPolicyConfig,
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
}

/// 軸 5: 6 ライフサイクルフック種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum HookEventKind {
    OnSessionStart,
    PreModelCall,
    PreToolUse,
    PostToolUse,
    PreCompact,
    OnStopCheck,
}

/// 軸 5: 単一フック実行定義（シェル非経由で直接実行）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HookSpec {
    pub executable: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_hook_timeout_ms")]
    #[ts(type = "number")]
    pub timeout_ms: u64,
    #[serde(default = "default_hook_max_output_bytes")]
    #[ts(type = "number")]
    pub max_output_bytes: u64,
    #[serde(default = "default_true")]
    pub fail_closed: bool,
}

/// 軸 5: ライフサイクルフック設定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HooksAxisConfig {
    #[serde(default = "default_max_stop_check_retries")]
    pub max_stop_check_retries: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub on_session_start: Option<HookSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub pre_model_call: Option<HookSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub pre_tool_use: Option<HookSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub post_tool_use: Option<HookSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub pre_compact: Option<HookSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub on_stop_check: Option<HookSpec>,
}

impl Default for HooksAxisConfig {
    fn default() -> Self {
        Self {
            max_stop_check_retries: default_max_stop_check_retries(),
            on_session_start: None,
            pre_model_call: None,
            pre_tool_use: None,
            post_tool_use: None,
            pre_compact: None,
            on_stop_check: None,
        }
    }
}

/// 軸 6: 推論強度指定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

/// 軸 6: 単一モデルルート定義。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ModelRouteSpec {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub max_output_tokens: Option<u32>,
}

/// 軸 6: モデルルーティング設定。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ModelsAxisConfig {
    pub primary: ModelRouteSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub compactor: Option<ModelRouteSpec>,
    #[serde(default)]
    #[ts(type = "Record<string, ModelRouteSpec>")]
    pub roles: BTreeMap<String, ModelRouteSpec>,
}

impl Default for ModelsAxisConfig {
    fn default() -> Self {
        Self {
            primary: ModelRouteSpec {
                provider_id: "openai".to_owned(),
                model_id: "gpt-4.1".to_owned(),
                endpoint: None,
                reasoning_effort: Some(ReasoningEffort::Medium),
                temperature: None,
                max_output_tokens: None,
            },
            compactor: None,
            roles: BTreeMap::new(),
        }
    }
}

/// LLM プロバイダアダプタ種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAdapterKind {
    OpenAi,
    Anthropic,
    Gemini,
    OpenRouter,
    Ollama,
    Bedrock,
    Vertex,
    OpenAiCompatible,
}

/// プロバイダ認証方式（定額プラン CLI とは完全分離）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthScheme {
    KeyringApiKey,
    CloudIam,
    NoneLocalOnly,
}

/// プロバイダ内モデルプリセットと単価メタデータ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProviderModelPreset {
    pub model_id: String,
    pub display_name: String,
    #[ts(type = "number")]
    pub context_window_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub input_cost_per_million_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub output_cost_per_million_usd: Option<f64>,
    #[serde(default)]
    pub supports_reasoning: bool,
}

/// フォーク境界 #2 (`presets/providers/default.toml`) のプロバイダ定義。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProviderPresetDescriptor {
    pub provider_id: String,
    pub display_name: String,
    pub adapter_kind: ProviderAdapterKind,
    pub auth_scheme: ProviderAuthScheme,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub default_endpoint: Option<String>,
    #[serde(default)]
    pub models: Vec<ProviderModelPreset>,
}

/// 軸 7: ワークフローステージ種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStageKind {
    Agent,
    HumanGate,
}

/// 軸 7: ステージ実行時の Git worktree 分離方針。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StageWorktreePolicy {
    #[default]
    Shared,
    Isolated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        branch_prefix: Option<String>,
    },
}

/// 軸 7: ステージ実行時の SSH リース要件（将来リモート実行連携用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct StageLeaseRequirement {
    pub target_id: String,
    pub os_user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub scope: Option<String>,
}

/// 軸 7: 単一ワークフローステージ定義。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowStageSpec {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    pub kind: WorkflowStageKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub driver_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub harness_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub role: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub worktree: StageWorktreePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub lease: Option<StageLeaseRequirement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub prompt_template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub gate_prompt: Option<String>,
}

/// 軸 7: ステージ DAG ワークフロー設定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowAxisConfig {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default = "default_true")]
    pub fail_fast: bool,
    #[serde(default)]
    pub stages: Vec<WorkflowStageSpec>,
}

/// ワークフロー全体の実行ステータス。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowRunStatus {
    Running,
    WaitingGate,
    Completed,
    Failed,
    Cancelled,
}

/// 個別ステージの実行ステータス。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStageRunStatus {
    Pending,
    Running,
    WaitingGate,
    Completed,
    Failed,
    Skipped,
    Cancelled,
}

/// 単一ステージの実行状態サマリ。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowStageRunSummary {
    pub stage_id: String,
    pub display_name: String,
    pub stage_kind: WorkflowStageKind,
    pub driver_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub harness_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub role: Option<String>,
    pub status: WorkflowStageRunStatus,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub active_attention_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub output_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub finished_at_ms: Option<u64>,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
}

/// ワークフロー実行詳細。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowRunDetail {
    pub workflow_run_id: String,
    pub workspace_id: String,
    pub harness_name: String,
    pub workflow_id: String,
    pub display_name: String,
    pub goal_prompt: String,
    pub status: WorkflowRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub stages: Vec<WorkflowStageRunSummary>,
    #[ts(type = "number")]
    pub created_at_ms: u64,
    #[ts(type = "number")]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub finished_at_ms: Option<u64>,
}

/// `harness.list` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HarnessListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
}

/// `harness.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct HarnessListResult {
    pub harnesses: Vec<HarnessSummary>,
    pub providers: Vec<ProviderPresetDescriptor>,
}

/// `harness.get` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HarnessGetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_id: Option<String>,
    pub name: String,
}

/// `harness.get` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct HarnessGetResult {
    pub summary: HarnessSummary,
    pub config: HarnessConfig,
    pub raw_toml: String,
}

/// `harness.save` の入力ソース（構造化設定または生 TOML）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HarnessSaveSource {
    Config { config: Box<HarnessConfig> },
    RawToml { raw_toml: String },
}

/// `harness.save` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct HarnessSaveParams {
    pub workspace_id: String,
    pub name: String,
    pub source: HarnessSaveSource,
    #[serde(default)]
    pub validate_only: bool,
}

/// `harness.save` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct HarnessSaveResult {
    pub summary: HarnessSummary,
    pub config: HarnessConfig,
    pub raw_toml: String,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// `harness.delete` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HarnessDeleteParams {
    pub workspace_id: String,
    pub name: String,
}

/// `harness.delete` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HarnessDeleteResult {
    pub deleted: bool,
}

/// `harness.inspect_prompt` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct HarnessInspectPromptParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub harness_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub config_override: Option<Box<HarnessConfig>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub working_dir: Option<String>,
}

/// `harness.inspect_prompt` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct HarnessInspectPromptResult {
    pub combined_prompt: String,
    #[ts(type = "number")]
    pub total_estimated_tokens: u64,
    pub sections: Vec<PromptSectionPreview>,
    pub resolved_model: ModelRouteSpec,
}

/// プロバイダ API キーの設定状態（平文・マスク文字列・文字数・ハッシュは一切保持しない）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct ProviderKeyStatus {
    pub provider_id: String,
    pub display_name: String,
    pub auth_scheme: ProviderAuthScheme,
    pub configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub updated_at_ms: Option<u64>,
}

/// `secret.set_provider_key` RPC パラメータ型（`Debug` 出力では `api_key` を常に赤塗りする）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SecretSetProviderKeyParams {
    pub provider_id: String,
    pub api_key: String,
}

impl fmt::Debug for SecretSetProviderKeyParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretSetProviderKeyParams")
            .field("provider_id", &self.provider_id)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

/// `secret.set_provider_key` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SecretSetProviderKeyResult {
    pub status: ProviderKeyStatus,
}

/// `secret.list_provider_keys` RPC パラメータ型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(type = "Record<string, never>")]
pub struct SecretListProviderKeysParams {}

/// `secret.list_provider_keys` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SecretListProviderKeysResult {
    pub providers: Vec<ProviderKeyStatus>,
    pub backend_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub backend_reason: Option<String>,
}

/// `secret.delete_provider_key` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SecretDeleteProviderKeyParams {
    pub provider_id: String,
}

/// `secret.delete_provider_key` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SecretDeleteProviderKeyResult {
    pub deleted: bool,
    pub status: ProviderKeyStatus,
}

/// `workflow.run` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowRunParams {
    pub workspace_id: String,
    pub harness_name: String,
    pub goal_prompt: String,
}

/// `workflow.run` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowRunResult {
    pub run: WorkflowRunDetail,
}

/// `workflow.status` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowStatusParams {
    pub workflow_run_id: String,
}

/// `workflow.status` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowStatusResult {
    pub run: WorkflowRunDetail,
}

/// `workflow.list` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowListParams {
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub limit: Option<u32>,
}

/// `workflow.list` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowListResult {
    pub runs: Vec<WorkflowRunDetail>,
}

/// `workflow.cancel` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowCancelParams {
    pub workflow_run_id: String,
}

/// `workflow.cancel` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorkflowCancelResult {
    pub cancelled: bool,
    pub run: WorkflowRunDetail,
}

/// `session.compact` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCompactParams {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub custom_instructions: Option<String>,
}

/// `session.compact` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCompactResult {
    pub compacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub record: Option<SessionCompactionRecord>,
}

/// `session.compactions` RPC パラメータ型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCompactionsParams {
    pub session_id: String,
}

/// `session.compactions` RPC 結果型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionCompactionsResult {
    pub records: Vec<SessionCompactionRecord>,
}
