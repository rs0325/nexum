//! `NexumHarnessDriver` / `HarnessLiveSession` 統合ドライバー（軸 1〜7 の実行ループ統合）。
//!
//! 認証二層分離規約に従い、`AuthLayer::ApiKeyOrIam` として `SecretStore` からのみ認証情報を解決する。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use nexum_contracts::{
    AttentionDecision, AttentionKind, AttentionOption, AttentionOptionTone, AuthLayer,
    BuiltinToolKind, CompactionTriggerKind, DriverAvailability, DriverCapabilities,
    DriverTurnInput, ExecutionTarget, HarnessConfig, HarnessScope, HookEventKind, ModelRouteSpec,
    NormalizedAgentEvent, PermissionMode, PolicyDecision, PolicyTargetKind, ProviderAuthScheme,
    ProviderPresetDescriptor, ScratchFileRef, SessionCompactionRecord, TurnStopReason,
};
use nexum_core::brand::BrandConfig;
use nexum_core::driver::{AgentDriver, BoxFuture, DriverError, LiveSession, SessionStartSpec};
use nexum_core::id::new_id;
use nexum_core::lease::RemoteTargetExecPort;
use nexum_core::secrets::SecretStore;
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::config::{HarnessRepository, validate_harness_config};
use crate::context::{CompactionInput, ContextManager, ScratchOffloader};
use crate::dag::BUILTIN_HARNESS_DRIVER_ID;
use crate::hooks::{
    StdioHookExecutor, StopCheckDecision, StopCheckLoopController, hook_spec_for_event,
};
use crate::llm::{
    LlmSummaryGenerator, LlmTransport, calculate_cost_usd, is_loopback_endpoint,
    resolve_compactor_route,
};
use crate::mcp::{McpFilterPolicy, RmcpClientPool, parse_mcp_tool_name};
use crate::policy::{BudgetTracker, PolicyEvaluationInput, PolicyEvaluator, apply_permission_mode};
use crate::ports::{
    AttentionBridge, AttentionRequest, BuiltinMcpToolBridge, ChatMessage, ChatRole, HarnessError,
    HookAction, HookExecutor, HookInput, LlmChatRequest, LlmDetailedStreamDelta, LlmStreamDelta,
    McpToolBridge, SubagentSpawnRequest, SubagentSpawnResult, SubagentSpawner, ToolCallRequest,
    ToolExecutionOutput, ToolExecutor,
};
use crate::prompt::{PromptBuildInput, build_system_prompt, resolve_model_route};
use crate::tools::{BuiltinToolExecutor, ToolExecutionContext, builtin_tool_definitions};

fn builtin_display_name() -> &'static str {
    static DISPLAY_NAME: OnceLock<String> = OnceLock::new();
    DISPLAY_NAME.get_or_init(|| format!("{} Built-in Harness", BrandConfig::load().app_name))
}

fn usd_to_microdollars(usd: f64) -> Option<u64> {
    if usd.is_finite() && usd > 0.0 {
        let micro = (usd * 1_000_000.0).round();
        if micro.is_finite() && micro >= 0.0 && micro < u64::MAX as f64 {
            return Some(micro as u64);
        }
    }
    None
}

fn is_valid_session_id_segment(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 128
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 自動コンパクション実行結果をデーモン永続化層へ通知するためのコールバックポート。
#[async_trait]
pub trait CompactionRecorder: Send + Sync {
    async fn record_compaction(&self, record: SessionCompactionRecord) -> Result<(), HarnessError>;
}

/// セッション ID から親ワークスペースルートを解決するためのポート（worktree 実行時のハーネス解決用）。
#[async_trait]
pub trait WorkspaceRootResolver: Send + Sync {
    async fn resolve_workspace_root(&self, session_id: &str) -> Option<PathBuf>;
}

/// 親セッション ID に紐づく `SubagentSpawner` を生成するファクトリ型。
pub type SubagentSpawnerFactory = Arc<dyn Fn(String) -> Arc<dyn SubagentSpawner> + Send + Sync>;

/// 内蔵ハーネスによる最小トークン単発完了の応答結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinimalOneshotResult {
    /// 生成されたテキスト本文。
    pub text: String,
    /// 実際に使用したプロバイダ・モデル表記（`<provider_id>::<model_id>`）。
    pub model_used: String,
    /// 入力トークン数（プロバイダから報告された場合）。
    pub input_tokens: Option<u64>,
    /// 出力トークン数（プロバイダから報告された場合）。
    pub output_tokens: Option<u64>,
}

/// 内蔵カスタム可能ハーネスドライバー（`driver_id = "nexum-harness"`）。
pub struct NexumHarnessDriver {
    data_dir: PathBuf,
    secret_store: Arc<dyn SecretStore>,
    providers: Vec<ProviderPresetDescriptor>,
    transport: Arc<dyn LlmTransport>,
    subagent_spawner: Option<Arc<dyn SubagentSpawner>>,
    subagent_spawner_factory: Arc<std::sync::RwLock<Option<SubagentSpawnerFactory>>>,
    compaction_recorder: Option<Arc<dyn CompactionRecorder>>,
    workspace_root_resolver: Option<Arc<dyn WorkspaceRootResolver>>,
    remote_exec_port: Option<Arc<dyn RemoteTargetExecPort>>,
    builtin_mcp_bridge: Option<Arc<dyn BuiltinMcpToolBridge>>,
    active_sessions: Arc<RwLock<HashMap<String, Weak<HarnessLiveSession>>>>,
}

impl NexumHarnessDriver {
    /// 必須依存を注入して `NexumHarnessDriver` を構築する。
    pub fn new(
        data_dir: PathBuf,
        secret_store: Arc<dyn SecretStore>,
        providers: Vec<ProviderPresetDescriptor>,
        transport: Arc<dyn LlmTransport>,
    ) -> Self {
        Self {
            data_dir,
            secret_store,
            providers,
            transport,
            subagent_spawner: None,
            subagent_spawner_factory: Arc::new(std::sync::RwLock::new(None)),
            compaction_recorder: None,
            workspace_root_resolver: None,
            remote_exec_port: None,
            builtin_mcp_bridge: None,
            active_sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// 固定の `SubagentSpawner` を設定する（単体テスト・直接利用向け）。
    pub fn with_subagent_spawner(mut self, spawner: Arc<dyn SubagentSpawner>) -> Self {
        self.subagent_spawner = Some(spawner);
        self
    }

    /// 親セッション ID ごとに `SubagentSpawner` を生成するファクトリを設定する（`nexumd` 統合向け）。
    pub fn with_subagent_spawner_factory(self, factory: SubagentSpawnerFactory) -> Self {
        self.set_subagent_spawner_factory(factory);
        self
    }

    /// 構築後に親セッション ID ごとの `SubagentSpawner` ファクトリを遅延接続する。
    pub fn set_subagent_spawner_factory(&self, factory: SubagentSpawnerFactory) {
        if let Ok(mut guard) = self.subagent_spawner_factory.write() {
            *guard = Some(factory);
        }
    }

    /// 自動コンパクション結果を永続化するレコーダを設定する。
    pub fn with_compaction_recorder(mut self, recorder: Arc<dyn CompactionRecorder>) -> Self {
        self.compaction_recorder = Some(recorder);
        self
    }

    /// セッション ID から親ワークスペースルートを解決するリゾルバを設定する。
    pub fn with_workspace_root_resolver(
        mut self,
        resolver: Arc<dyn WorkspaceRootResolver>,
    ) -> Self {
        self.workspace_root_resolver = Some(resolver);
        self
    }

    /// `ExecutionTarget::SshLease` 向けのリモート実行ポートを設定する。
    pub fn with_remote_exec_port(mut self, port: Arc<dyn RemoteTargetExecPort>) -> Self {
        self.remote_exec_port = Some(port);
        self
    }

    /// 内蔵 DB MCP ツール等を提供する `BuiltinMcpToolBridge` を設定する。
    pub fn with_builtin_mcp_bridge(mut self, bridge: Arc<dyn BuiltinMcpToolBridge>) -> Self {
        self.builtin_mcp_bridge = Some(bridge);
        self
    }

    /// 稼働中セッションに対する手動コンパクション（`session.compact`）を実行する。
    pub async fn manual_compact(
        &self,
        session_id: &str,
        custom_instructions: Option<&str>,
        seq_id: u64,
    ) -> Result<Option<SessionCompactionRecord>, DriverError> {
        let live = {
            let guard = self.active_sessions.read().await;
            guard.get(session_id).and_then(Weak::upgrade)
        };
        let Some(live) = live else {
            return Ok(None);
        };
        let record = live.manual_compact(custom_instructions, seq_id).await?;
        Ok(Some(record))
    }

    /// MCP・stdio フック・ツール定義・`AGENTS.md` を一切読み込まず、
    /// 最小トークンで 1 往復の単発推論を実行する（略語解説エージェント等の軽量用途向け）。
    ///
    /// 認証二層分離規約（`AuthLayer::ApiKeyOrIam`）に従い、必ず `preflight_check_route` で
    /// `SecretStore` の API キー / IAM または `NoneLocalOnly` ループバック境界を事前検証する。
    pub async fn complete_oneshot_minimal(
        &self,
        workspace_root: Option<&std::path::Path>,
        harness_name: Option<&str>,
        model_override: Option<&str>,
        system_prompt: &str,
        user_prompt: &str,
        max_output_tokens: Option<u32>,
    ) -> Result<MinimalOneshotResult, DriverError> {
        const DEFAULT_MINIMAL_MAX_OUTPUT_TOKENS: u32 = 320;

        let harness_name = harness_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default");
        let repo = HarnessRepository::new(workspace_root.map(PathBuf::from));
        let loaded = repo.get(harness_name).map_err(DriverError::from)?;
        validate_harness_config(&loaded.config, workspace_root).map_err(DriverError::from)?;

        let route = resolve_model_route(&loaded.config.models, None, model_override);
        self.preflight_check_route(&route)
            .map_err(DriverError::from)?;

        let request = LlmChatRequest {
            route: route.clone(),
            system_prompt: system_prompt.to_owned(),
            messages: vec![ChatMessage {
                role: ChatRole::User,
                content: user_prompt.to_owned(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            }],
            tools: Vec::new(),
            temperature: Some(0.1),
            max_output_tokens: Some(max_output_tokens.unwrap_or(DEFAULT_MINIMAL_MAX_OUTPUT_TOKENS)),
        };

        let mut stream = self
            .transport
            .stream_chat(request)
            .await
            .map_err(DriverError::from)?;

        let mut text = String::new();
        let mut input_tokens: Option<u64> = None;
        let mut output_tokens: Option<u64> = None;

        while let Some(item) = stream.next().await {
            match item.map_err(DriverError::from)? {
                LlmStreamDelta::TextDelta { delta } => text.push_str(&delta),
                LlmStreamDelta::Usage { usage } => {
                    input_tokens =
                        Some(input_tokens.unwrap_or(0).saturating_add(usage.input_tokens));
                    output_tokens = Some(
                        output_tokens
                            .unwrap_or(0)
                            .saturating_add(usage.output_tokens),
                    );
                }
                LlmStreamDelta::Done => break,
                LlmStreamDelta::ThoughtDelta { .. } | LlmStreamDelta::ToolCallRequested { .. } => {}
            }
        }

        Ok(MinimalOneshotResult {
            text,
            model_used: format!("{}::{}", route.provider_id, route.model_id),
            input_tokens,
            output_tokens,
        })
    }

    /// 通信開始前にプロバイダ定義と認証情報（OS キーリング / ループバック境界）を検証する。
    fn preflight_check_route(&self, route: &ModelRouteSpec) -> Result<(), HarnessError> {
        let provider = self
            .providers
            .iter()
            .find(|p| p.provider_id == route.provider_id)
            .ok_or_else(|| {
                HarnessError::InvalidConfig(format!("unknown provider_id: {}", route.provider_id))
            })?;

        match provider.auth_scheme {
            ProviderAuthScheme::KeyringApiKey | ProviderAuthScheme::CloudIam => {
                let secret = self.secret_store.get_provider_key(&provider.provider_id)?;
                match secret {
                    Some(s) if !s.is_empty() => Ok(()),
                    _ => Err(HarnessError::SecretNotConfigured(
                        provider.provider_id.clone(),
                    )),
                }
            }
            ProviderAuthScheme::NoneLocalOnly => {
                let endpoint = route
                    .endpoint
                    .as_deref()
                    .or(provider.default_endpoint.as_deref());
                match endpoint {
                    Some(ep) if is_loopback_endpoint(ep) => Ok(()),
                    Some(ep) => Err(HarnessError::AuthBoundaryViolation(format!(
                        "provider '{}' with none_local_only cannot connect to non-loopback host: {ep}",
                        provider.provider_id
                    ))),
                    None => Err(HarnessError::AuthBoundaryViolation(format!(
                        "provider '{}' uses none_local_only without a loopback endpoint",
                        provider.provider_id
                    ))),
                }
            }
        }
    }
}

impl AgentDriver for NexumHarnessDriver {
    fn driver_id(&self) -> &str {
        BUILTIN_HARNESS_DRIVER_ID
    }

    fn display_name(&self) -> &str {
        builtin_display_name()
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_streaming: true,
            supports_native_resume: true,
            supports_fork_session: true,
            supports_cancel: true,
            supports_remote_target: self.remote_exec_port.is_some(),
            auth_layer: AuthLayer::ApiKeyOrIam,
            supports_mid_turn_steer: true,
        }
    }

    fn check_availability(&self) -> BoxFuture<'_, DriverAvailability> {
        Box::pin(async move {
            match self.secret_store.is_available() {
                Ok(()) => DriverAvailability {
                    available: true,
                    resolved_command: Some("builtin:nexum-harness".to_owned()),
                    reason: None,
                },
                Err(err) => DriverAvailability {
                    available: true,
                    resolved_command: Some("builtin:nexum-harness".to_owned()),
                    reason: Some(format!("secret store unavailable: {err}")),
                },
            }
        })
    }

    fn start_session<'a>(
        &'a self,
        spec: SessionStartSpec,
        event_tx: mpsc::Sender<NormalizedAgentEvent>,
    ) -> BoxFuture<'a, Result<Arc<dyn LiveSession>, DriverError>> {
        Box::pin(async move {
            let working_dir = match &spec.target {
                ExecutionTarget::Local { working_dir } => PathBuf::from(working_dir),
                ExecutionTarget::SshLease {
                    target_id,
                    working_dir,
                    ..
                } => {
                    if self.remote_exec_port.is_none() {
                        return Err(DriverError::UnsupportedTarget(format!(
                            "SSH lease target '{target_id}' requires remote_exec_port on nexum-harness"
                        )));
                    }
                    PathBuf::from(working_dir)
                }
            };

            let workspace_root = match &self.workspace_root_resolver {
                Some(resolver) => resolver
                    .resolve_workspace_root(&spec.session_id)
                    .await
                    .unwrap_or_else(|| working_dir.clone()),
                None => working_dir.clone(),
            };

            let harness_name = spec.harness_name.as_deref().unwrap_or("default");
            let repo = HarnessRepository::new(Some(workspace_root.clone()));
            let loaded = repo.get(harness_name).map_err(DriverError::from)?;
            validate_harness_config(&loaded.config, Some(&workspace_root))
                .map_err(DriverError::from)?;

            let route = resolve_model_route(
                &loaded.config.models,
                spec.harness_role.as_deref(),
                spec.model_override.as_deref(),
            );
            self.preflight_check_route(&route)
                .map_err(DriverError::from)?;

            let prompt_output = build_system_prompt(&PromptBuildInput {
                workspace_root: &workspace_root,
                working_dir: &working_dir,
                target: spec.target.clone(),
                git_branch: None,
                config: &loaded.config,
                role: spec.harness_role.as_deref(),
                harness_scope: loaded.summary.scope,
            })
            .map_err(DriverError::from)?;

            let policy_evaluator =
                PolicyEvaluator::new(loaded.config.policy.clone()).map_err(DriverError::from)?;
            let budget_tracker = BudgetTracker::new(loaded.config.policy.budget.clone());

            let has_enabled_mcp = loaded.config.tools.mcp_servers.iter().any(|s| s.enabled);
            let mcp_pool = if has_enabled_mcp {
                Arc::new(
                    RmcpClientPool::connect_from_config(
                        loaded.config.tools.clone(),
                        spec.harness_role.clone(),
                    )
                    .await
                    .map_err(DriverError::from)?,
                )
            } else {
                Arc::new(RmcpClientPool::new(
                    loaded.config.tools.clone(),
                    spec.harness_role.clone(),
                ))
            };

            let active_subprocesses = Arc::new(StdMutex::new(HashSet::new()));
            let hook_executor = Arc::new(
                StdioHookExecutor::new(workspace_root.clone())
                    .with_tracked_pids(Arc::clone(&active_subprocesses)),
            );
            if let Some(start_hook) =
                hook_spec_for_event(&loaded.config.hooks, HookEventKind::OnSessionStart)
            {
                let hook_input = HookInput {
                    event: HookEventKind::OnSessionStart,
                    session_id: spec.session_id.clone(),
                    turn_id: None,
                    role: spec.harness_role.clone(),
                    payload: json!({
                        "harness_name": harness_name,
                        "provider_id": route.provider_id,
                        "model_id": route.model_id,
                    }),
                };
                let outcome = match hook_executor.run_hook(start_hook, &hook_input).await {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        let _ = mcp_pool.shutdown().await;
                        return Err(DriverError::from(err));
                    }
                };
                if outcome.action == HookAction::Reject {
                    let _ = mcp_pool.shutdown().await;
                    return Err(DriverError::from(HarnessError::HookExecutionFailed(
                        outcome.reject_reason.unwrap_or_else(|| {
                            "on_session_start hook rejected session start".to_owned()
                        }),
                    )));
                }
            }

            let subagent_spawner = self
                .subagent_spawner_factory
                .read()
                .ok()
                .and_then(|guard| {
                    guard
                        .as_ref()
                        .map(|factory| factory(spec.session_id.clone()))
                })
                .or_else(|| self.subagent_spawner.clone());

            let session = Arc::new(HarnessLiveSession {
                session_id: spec.session_id.clone(),
                workspace_root,
                working_dir,
                data_dir: self.data_dir.clone(),
                target: spec.target,
                role: spec.harness_role,
                config: loaded.config,
                harness_scope: loaded.summary.scope,
                route,
                system_prompt: prompt_output.combined_prompt,
                system_prompt_tokens: prompt_output.total_estimated_tokens,
                providers: self.providers.clone(),
                transport: Arc::clone(&self.transport),
                hook_executor,
                mcp_pool,
                subagent_spawner,
                compaction_recorder: self.compaction_recorder.clone(),
                remote_exec_port: self.remote_exec_port.clone(),
                builtin_mcp_bridge: self.builtin_mcp_bridge.clone(),
                event_tx,
                conversation: Arc::new(Mutex::new(ConversationState {
                    messages: Vec::new(),
                    scratch_files: Vec::new(),
                    policy_evaluator,
                    budget_tracker,
                })),
                pending_attentions: Arc::new(Mutex::new(HashMap::new())),
                active_turn: Mutex::new(None),
                turn_active: Arc::new(AtomicBool::new(false)),
                active_subprocesses,
                active_sessions_registry: Arc::clone(&self.active_sessions),
            });

            {
                let mut guard = self.active_sessions.write().await;
                guard.retain(|_, weak| weak.strong_count() > 0);
                guard.insert(spec.session_id.clone(), Arc::downgrade(&session));
            }

            let _ = session
                .event_tx
                .send(NormalizedAgentEvent::ExternalSessionBound {
                    external_session_id: spec.session_id,
                })
                .await;

            Ok(session as Arc<dyn LiveSession>)
        })
    }
}

struct ConversationState {
    messages: Vec<ChatMessage>,
    scratch_files: Vec<ScratchFileRef>,
    policy_evaluator: PolicyEvaluator,
    budget_tracker: BudgetTracker,
}

#[derive(Default)]
struct SteerInboxState {
    closed: bool,
    queue: VecDeque<DriverTurnInput>,
}

type SharedSteerInbox = Arc<StdMutex<SteerInboxState>>;

struct ActiveTurnHandle {
    cancel_tx: watch::Sender<bool>,
    steer_inbox: SharedSteerInbox,
    join_handle: JoinHandle<()>,
}

/// 稼働中の内蔵ハーネスライブセッション。
pub struct HarnessLiveSession {
    session_id: String,
    workspace_root: PathBuf,
    working_dir: PathBuf,
    data_dir: PathBuf,
    target: ExecutionTarget,
    role: Option<String>,
    config: HarnessConfig,
    harness_scope: HarnessScope,
    route: ModelRouteSpec,
    system_prompt: String,
    system_prompt_tokens: u64,
    providers: Vec<ProviderPresetDescriptor>,
    transport: Arc<dyn LlmTransport>,
    hook_executor: Arc<StdioHookExecutor>,
    mcp_pool: Arc<RmcpClientPool>,
    subagent_spawner: Option<Arc<dyn SubagentSpawner>>,
    compaction_recorder: Option<Arc<dyn CompactionRecorder>>,
    remote_exec_port: Option<Arc<dyn RemoteTargetExecPort>>,
    builtin_mcp_bridge: Option<Arc<dyn BuiltinMcpToolBridge>>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    conversation: Arc<Mutex<ConversationState>>,
    pending_attentions: Arc<Mutex<HashMap<String, oneshot::Sender<AttentionDecision>>>>,
    active_turn: Mutex<Option<ActiveTurnHandle>>,
    turn_active: Arc<AtomicBool>,
    active_subprocesses: Arc<StdMutex<HashSet<u32>>>,
    active_sessions_registry: Arc<RwLock<HashMap<String, Weak<HarnessLiveSession>>>>,
}

impl HarnessLiveSession {
    /// 現在の会話履歴を手動コンパクションし、生成された `SessionCompactionRecord` を返す。
    pub async fn manual_compact(
        &self,
        custom_instructions: Option<&str>,
        seq_id: u64,
    ) -> Result<SessionCompactionRecord, DriverError> {
        if self.turn_active.load(Ordering::Acquire) {
            return Err(DriverError::InvalidState(format!(
                "cannot compact session {} while a turn is active",
                self.session_id
            )));
        }

        let (messages_snapshot, scratch_snapshot) = {
            let state = self.conversation.lock().await;
            (state.messages.clone(), state.scratch_files.clone())
        };

        if let Some(hook) = hook_spec_for_event(&self.config.hooks, HookEventKind::PreCompact) {
            let input = HookInput {
                event: HookEventKind::PreCompact,
                session_id: self.session_id.clone(),
                turn_id: None,
                role: self.role.clone(),
                payload: json!({
                    "trigger_kind": "manual",
                    "message_count": messages_snapshot.len(),
                }),
            };
            let outcome = self
                .hook_executor
                .run_hook(hook, &input)
                .await
                .map_err(DriverError::from)?;
            if outcome.action == HookAction::Reject {
                return Err(DriverError::from(HarnessError::HookExecutionFailed(
                    outcome.reject_reason.unwrap_or_else(|| {
                        "pre_compact hook rejected manual compaction".to_owned()
                    }),
                )));
            }
        }

        let compactor_route = resolve_compactor_route(&self.config.models);
        let generator = LlmSummaryGenerator::new(Arc::clone(&self.transport));
        let outcome = ContextManager::compact(CompactionInput {
            messages: &messages_snapshot,
            system_prompt: &self.system_prompt,
            workspace_root: &self.workspace_root,
            config: &self.config.context,
            compactor_route: &compactor_route,
            summary_generator: Some(&generator),
            custom_instructions,
            trigger_kind: CompactionTriggerKind::Manual,
            session_id: &self.session_id,
            turn_id: None,
            seq_id,
            scratch_files: scratch_snapshot,
        })
        .await
        .map_err(DriverError::from)?;

        if self.turn_active.load(Ordering::Acquire) {
            return Err(DriverError::InvalidState(format!(
                "cannot apply compaction to session {} while a turn is active",
                self.session_id
            )));
        }

        {
            let mut state = self.conversation.lock().await;
            state.messages = outcome.messages;
            if let Some(usage) = outcome.compactor_usage {
                let cost = if usage.estimated_cost_usd > 0.0 {
                    usage.estimated_cost_usd
                } else {
                    calculate_cost_usd(
                        &self.providers,
                        &compactor_route.provider_id,
                        &compactor_route.model_id,
                        &usage,
                    )
                };
                state.budget_tracker.record_usage(usage.input_tokens, cost);
            }
        }

        Ok(outcome.record)
    }

    fn effective_builtin_tools(&self) -> Vec<BuiltinToolKind> {
        self.role
            .as_deref()
            .and_then(|r| self.config.tools.roles.get(r))
            .and_then(|ov| ov.builtin.clone())
            .unwrap_or_else(|| self.config.tools.builtin.clone())
    }

    fn resolve_current_system_prompt(&self) -> (String, u64) {
        match build_system_prompt(&PromptBuildInput {
            workspace_root: &self.workspace_root,
            working_dir: &self.working_dir,
            target: self.target.clone(),
            git_branch: None,
            config: &self.config,
            role: self.role.as_deref(),
            harness_scope: self.harness_scope,
        }) {
            Ok(out) => (out.combined_prompt, out.total_estimated_tokens),
            Err(_) => (self.system_prompt.clone(), self.system_prompt_tokens),
        }
    }

    async fn clear_pending_attentions(&self) {
        let mut guard = self.pending_attentions.lock().await;
        guard.clear();
    }
}

impl LiveSession for HarnessLiveSession {
    fn external_session_id(&self) -> Option<String> {
        Some(self.session_id.clone())
    }

    fn tracked_pids(&self) -> Vec<u32> {
        let mut combined: Vec<u32> = self
            .active_subprocesses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .copied()
            .filter(|&pid| pid != 0)
            .collect();
        combined.extend(
            self.mcp_pool
                .tracked_pids()
                .into_iter()
                .filter(|&pid| pid != 0),
        );
        combined.sort_unstable();
        combined.dedup();
        combined
    }

    fn send_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let mut active = self.active_turn.lock().await;
            if self.turn_active.load(Ordering::Acquire) {
                return Err(DriverError::InvalidState(format!(
                    "a turn is already running for session {}",
                    self.session_id
                )));
            }
            if let Some(prev) = active.take()
                && !prev.join_handle.is_finished()
            {
                let mut join = prev.join_handle;
                if tokio::time::timeout(Duration::from_secs(2), &mut join)
                    .await
                    .is_err()
                {
                    join.abort();
                    let _ = join.await;
                }
            }

            let (cancel_tx, cancel_rx) = watch::channel(false);
            let steer_inbox = Arc::new(StdMutex::new(SteerInboxState::default()));
            let (system_prompt, system_prompt_tokens) = self.resolve_current_system_prompt();

            self.turn_active.store(true, Ordering::Release);

            let ctx = TurnExecutionContext {
                session_id: self.session_id.clone(),
                workspace_root: self.workspace_root.clone(),
                working_dir: self.working_dir.clone(),
                data_dir: self.data_dir.clone(),
                target: self.target.clone(),
                role: self.role.clone(),
                permission_mode: input.permission_mode,
                config: self.config.clone(),
                route: self.route.clone(),
                system_prompt,
                system_prompt_tokens,
                effective_builtin_tools: self.effective_builtin_tools(),
                providers: self.providers.clone(),
                transport: Arc::clone(&self.transport),
                hook_executor: Arc::clone(&self.hook_executor),
                mcp_pool: Arc::clone(&self.mcp_pool),
                subagent_spawner: self.subagent_spawner.clone(),
                compaction_recorder: self.compaction_recorder.clone(),
                remote_exec_port: self.remote_exec_port.clone(),
                builtin_mcp_bridge: self.builtin_mcp_bridge.clone(),
                event_tx: self.event_tx.clone(),
                conversation: Arc::clone(&self.conversation),
                pending_attentions: Arc::clone(&self.pending_attentions),
                cancel_rx,
                turn_active: Arc::clone(&self.turn_active),
                steer_inbox: Arc::clone(&steer_inbox),
                active_subprocesses: Arc::clone(&self.active_subprocesses),
            };

            let join_handle = tokio::spawn(async move {
                ctx.run_turn(input).await;
            });

            *active = Some(ActiveTurnHandle {
                cancel_tx,
                steer_inbox,
                join_handle,
            });
            Ok(())
        })
    }

    fn steer_turn<'a>(&'a self, input: DriverTurnInput) -> BoxFuture<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let steer_inbox = {
                let active = self.active_turn.lock().await;
                if !self.turn_active.load(Ordering::Acquire) {
                    return Err(DriverError::InvalidState(
                        "no active harness turn to steer".to_owned(),
                    ));
                }
                let Some(handle) = active.as_ref() else {
                    return Err(DriverError::InvalidState(
                        "no active harness turn to steer".to_owned(),
                    ));
                };
                Arc::clone(&handle.steer_inbox)
            };

            let mut state = steer_inbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return Err(DriverError::InvalidState(
                    "active harness turn has already finished".to_owned(),
                ));
            }
            state.queue.push_back(input);
            Ok(())
        })
    }

    fn cancel_turn(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let active = self.active_turn.lock().await;
            if let Some(handle) = active.as_ref() {
                let _ = handle.cancel_tx.send(true);
            }
            drop(active);
            self.clear_pending_attentions().await;
            Ok(())
        })
    }

    fn resolve_attention<'a>(
        &'a self,
        attention_id: &'a str,
        decision: AttentionDecision,
    ) -> BoxFuture<'a, Result<(), DriverError>> {
        let id = attention_id.to_owned();
        Box::pin(async move {
            let sender = {
                let mut guard = self.pending_attentions.lock().await;
                guard.remove(&id)
            };
            let Some(tx) = sender else {
                return Err(DriverError::InvalidState(format!(
                    "no pending attention item: {id}"
                )));
            };
            let _ = tx.send(decision);
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(async move {
            let handle = self.active_turn.lock().await.take();
            if let Some(active) = handle {
                let _ = active.cancel_tx.send(true);
                self.clear_pending_attentions().await;
                let mut join = active.join_handle;
                let timed_out = tokio::select! {
                    _ = &mut join => false,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => true,
                };
                if timed_out {
                    join.abort();
                    let _ = join.await;
                }
            } else {
                self.clear_pending_attentions().await;
            }

            {
                let mut reg = self.active_sessions_registry.write().await;
                reg.remove(&self.session_id);
            }

            let _ = self.mcp_pool.shutdown().await;
            Ok(())
        })
    }
}

struct SessionAttentionBridge {
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    pending_attentions: Arc<Mutex<HashMap<String, oneshot::Sender<AttentionDecision>>>>,
    cancel_rx: watch::Receiver<bool>,
}

#[async_trait]
impl AttentionBridge for SessionAttentionBridge {
    async fn request_attention(
        &self,
        request: AttentionRequest,
    ) -> Result<AttentionDecision, HarnessError> {
        if *self.cancel_rx.borrow() {
            return Err(HarnessError::Cancelled);
        }

        let attention_id = new_id("att");
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending_attentions.lock().await;
            guard.insert(attention_id.clone(), tx);
        }

        let send_res = self
            .event_tx
            .send(NormalizedAgentEvent::AttentionRequired {
                turn_id: request.turn_id,
                attention_id: attention_id.clone(),
                reason: request.reason,
                kind: Some(request.kind),
                title: Some(request.title),
                description: request.description,
                payload_json: request.payload_json,
                options: request.options,
            })
            .await;

        if send_res.is_err() {
            let mut guard = self.pending_attentions.lock().await;
            guard.remove(&attention_id);
            return Err(HarnessError::Cancelled);
        }

        let mut cancel_rx = self.cancel_rx.clone();
        if *cancel_rx.borrow() {
            let mut guard = self.pending_attentions.lock().await;
            guard.remove(&attention_id);
            return Err(HarnessError::Cancelled);
        }

        tokio::select! {
            res = rx => {
                res.map_err(|_| HarnessError::Cancelled)
            }
            _ = async {
                while !*cancel_rx.borrow() {
                    if cancel_rx.changed().await.is_err() {
                        break;
                    }
                }
            } => {
                let mut guard = self.pending_attentions.lock().await;
                guard.remove(&attention_id);
                Err(HarnessError::Cancelled)
            }
        }
    }

    async fn post_attention(&self, request: AttentionRequest) -> Result<String, HarnessError> {
        if *self.cancel_rx.borrow() {
            return Err(HarnessError::Cancelled);
        }

        let attention_id = new_id("att");
        self.event_tx
            .send(NormalizedAgentEvent::AttentionRequired {
                turn_id: request.turn_id,
                attention_id: attention_id.clone(),
                reason: request.reason,
                kind: Some(request.kind),
                title: Some(request.title),
                description: request.description,
                payload_json: request.payload_json,
                options: request.options,
            })
            .await
            .map_err(|_| HarnessError::Cancelled)?;

        Ok(attention_id)
    }
}

struct EmittingSubagentSpawner {
    inner: Arc<dyn SubagentSpawner>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
}

#[async_trait]
impl SubagentSpawner for EmittingSubagentSpawner {
    async fn spawn_subagent(
        &self,
        request: SubagentSpawnRequest,
    ) -> Result<SubagentSpawnResult, HarnessError> {
        let role = request.role.clone();
        let result = self.inner.spawn_subagent(request).await?;
        let _ = self
            .event_tx
            .send(NormalizedAgentEvent::SubagentLinked {
                child_session_id: result.child_session_id.clone(),
                role: Some(role),
            })
            .await;
        Ok(result)
    }
}

struct TurnActiveGuard {
    turn_active: Arc<AtomicBool>,
    steer_inbox: SharedSteerInbox,
}

impl Drop for TurnActiveGuard {
    fn drop(&mut self) {
        let mut inbox = self
            .steer_inbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inbox.closed = true;
        self.turn_active.store(false, Ordering::Release);
    }
}

struct TurnExecutionContext {
    session_id: String,
    workspace_root: PathBuf,
    working_dir: PathBuf,
    data_dir: PathBuf,
    target: ExecutionTarget,
    role: Option<String>,
    permission_mode: PermissionMode,
    config: HarnessConfig,
    route: ModelRouteSpec,
    system_prompt: String,
    system_prompt_tokens: u64,
    effective_builtin_tools: Vec<BuiltinToolKind>,
    providers: Vec<ProviderPresetDescriptor>,
    transport: Arc<dyn LlmTransport>,
    hook_executor: Arc<StdioHookExecutor>,
    mcp_pool: Arc<RmcpClientPool>,
    subagent_spawner: Option<Arc<dyn SubagentSpawner>>,
    compaction_recorder: Option<Arc<dyn CompactionRecorder>>,
    remote_exec_port: Option<Arc<dyn RemoteTargetExecPort>>,
    builtin_mcp_bridge: Option<Arc<dyn BuiltinMcpToolBridge>>,
    event_tx: mpsc::Sender<NormalizedAgentEvent>,
    conversation: Arc<Mutex<ConversationState>>,
    pending_attentions: Arc<Mutex<HashMap<String, oneshot::Sender<AttentionDecision>>>>,
    cancel_rx: watch::Receiver<bool>,
    turn_active: Arc<AtomicBool>,
    steer_inbox: SharedSteerInbox,
    active_subprocesses: Arc<StdMutex<HashSet<u32>>>,
}

impl TurnExecutionContext {
    fn is_cancelled(&self) -> bool {
        *self.cancel_rx.borrow()
    }

    async fn wait_cancelled(&self) {
        let mut rx = self.cancel_rx.clone();
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }

    async fn run_cancellable<F, T>(&self, fut: F) -> Result<T, HarnessError>
    where
        F: std::future::Future<Output = Result<T, HarnessError>>,
    {
        if self.is_cancelled() {
            return Err(HarnessError::Cancelled);
        }
        tokio::select! {
            biased;
            _ = self.wait_cancelled() => Err(HarnessError::Cancelled),
            res = fut => res,
        }
    }

    fn attention_bridge(&self) -> Arc<dyn AttentionBridge> {
        Arc::new(SessionAttentionBridge {
            event_tx: self.event_tx.clone(),
            pending_attentions: Arc::clone(&self.pending_attentions),
            cancel_rx: self.cancel_rx.clone(),
        })
    }

    async fn emit(&self, event: NormalizedAgentEvent) {
        let _ = self.event_tx.send(event).await;
    }

    async fn emit_turn_finished(&self, turn_id: String, stop_reason: TurnStopReason) {
        self.turn_active.store(false, Ordering::Release);
        self.emit(NormalizedAgentEvent::TurnFinished {
            turn_id,
            stop_reason,
        })
        .await;
    }

    async fn emit_error_and_finish(&self, turn_id: &str, code: &str, message: String) {
        self.emit(NormalizedAgentEvent::SessionError {
            code: code.to_owned(),
            message,
        })
        .await;
        self.emit_turn_finished(turn_id.to_owned(), TurnStopReason::Error)
            .await;
    }

    fn drain_steered_inputs(&self) -> Vec<DriverTurnInput> {
        let mut inbox = self
            .steer_inbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inbox.queue.drain(..).collect()
    }

    fn try_drain_or_close_inbox(&self) -> Option<Vec<DriverTurnInput>> {
        let mut inbox = self
            .steer_inbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inbox.queue.is_empty() {
            inbox.closed = true;
            None
        } else {
            Some(inbox.queue.drain(..).collect())
        }
    }

    async fn apply_steered_inputs(&mut self, inputs: Vec<DriverTurnInput>) {
        if inputs.is_empty() {
            return;
        }
        let mut state = self.conversation.lock().await;
        for item in inputs {
            self.permission_mode = item.permission_mode;
            state.messages.push(ChatMessage {
                role: ChatRole::User,
                content: item.prompt,
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            });
        }
    }

    async fn run_turn(mut self, input: DriverTurnInput) {
        let _active_guard = TurnActiveGuard {
            turn_active: Arc::clone(&self.turn_active),
            steer_inbox: Arc::clone(&self.steer_inbox),
        };
        let turn_id = input.turn_id.clone();
        self.emit(NormalizedAgentEvent::TurnStarted {
            turn_id: turn_id.clone(),
        })
        .await;

        {
            let mut state = self.conversation.lock().await;
            state.messages.push(ChatMessage {
                role: ChatRole::User,
                content: input.prompt,
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            });
        }

        let mut stop_check_ctrl =
            StopCheckLoopController::new(self.config.hooks.max_stop_check_retries);
        let attention_bridge = self.attention_bridge();

        loop {
            if self.is_cancelled() {
                self.emit_turn_finished(turn_id, TurnStopReason::Cancelled)
                    .await;
                return;
            }

            let steered = self.drain_steered_inputs();
            self.apply_steered_inputs(steered).await;

            // 軸 2: 自動コンパクション判定
            match self.maybe_auto_compact(&turn_id).await {
                Ok(()) => {}
                Err(HarnessError::Cancelled) => {
                    self.emit_turn_finished(turn_id, TurnStopReason::Cancelled)
                        .await;
                    return;
                }
                Err(err) => {
                    self.emit_error_and_finish(&turn_id, "compaction_failed", err.to_string())
                        .await;
                    return;
                }
            }

            // 軸 4: 予算サーキットブレーカー検査
            match self
                .check_budget_gate(&turn_id, attention_bridge.as_ref())
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    self.emit_turn_finished(turn_id, TurnStopReason::Cancelled)
                        .await;
                    return;
                }
                Err(err) => {
                    self.emit_error_and_finish(&turn_id, "budget_gate_error", err.to_string())
                        .await;
                    return;
                }
            }

            // 軸 5: pre_model_call フック
            if let Some(hook) = hook_spec_for_event(&self.config.hooks, HookEventKind::PreModelCall)
            {
                let msg_count = self.conversation.lock().await.messages.len();
                let hook_input = HookInput {
                    event: HookEventKind::PreModelCall,
                    session_id: self.session_id.clone(),
                    turn_id: Some(turn_id.clone()),
                    role: self.role.clone(),
                    payload: json!({
                        "provider_id": self.route.provider_id,
                        "model_id": self.route.model_id,
                        "message_count": msg_count,
                    }),
                };
                match self
                    .run_cancellable(self.hook_executor.run_hook(hook, &hook_input))
                    .await
                {
                    Ok(outcome) if outcome.action == HookAction::Reject => {
                        let reason = outcome.reject_reason.unwrap_or_else(|| {
                            "pre_model_call hook rejected model call".to_owned()
                        });
                        self.emit_error_and_finish(&turn_id, "hook_execution_failed", reason)
                            .await;
                        return;
                    }
                    Ok(_) => {}
                    Err(HarnessError::Cancelled) => {
                        self.emit_turn_finished(turn_id, TurnStopReason::Cancelled)
                            .await;
                        return;
                    }
                    Err(err) => {
                        self.emit_error_and_finish(
                            &turn_id,
                            "hook_execution_failed",
                            err.to_string(),
                        )
                        .await;
                        return;
                    }
                }
            }

            // 軸 3: ツール定義収集（組み込み + 内蔵 MCP + 外部 MCP）
            let mut tool_defs = builtin_tool_definitions(&self.effective_builtin_tools);
            if let Some(bridge) = &self.builtin_mcp_bridge {
                tool_defs.extend(bridge.tool_definitions().into_iter().filter(|def| {
                    McpFilterPolicy::is_allowed(
                        "builtin",
                        &def.name,
                        &self.config.tools,
                        self.role.as_deref(),
                    )
                }));
            }
            if !self.mcp_pool.connected_server_ids().await.is_empty() {
                match self.mcp_pool.list_mcp_tools().await {
                    Ok(mcp_tools) => tool_defs.extend(mcp_tools),
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to list MCP tools; continuing with builtins");
                    }
                }
            }

            // 軸 6: LLM ストリーミング呼び出し
            let messages_snapshot = self.conversation.lock().await.messages.clone();
            let request = LlmChatRequest {
                route: self.route.clone(),
                system_prompt: self.system_prompt.clone(),
                messages: messages_snapshot,
                tools: tool_defs,
                temperature: self.route.temperature,
                max_output_tokens: self.route.max_output_tokens,
            };

            let mut stream = match self
                .run_cancellable(self.transport.stream_chat_detailed(request))
                .await
            {
                Ok(stream) => stream,
                Err(HarnessError::Cancelled) => {
                    self.emit_turn_finished(turn_id, TurnStopReason::Cancelled)
                        .await;
                    return;
                }
                Err(err) => {
                    self.emit_error_and_finish(&turn_id, error_code_str(&err), err.to_string())
                        .await;
                    return;
                }
            };

            let mut assistant_text = String::new();
            let mut tool_calls: Vec<ToolCallRequest> = Vec::new();
            let mut cancelled_mid_stream = false;

            loop {
                tokio::select! {
                    biased;
                    _ = async {
                        while !*self.cancel_rx.borrow() {
                            if self.cancel_rx.changed().await.is_err() {
                                break;
                            }
                        }
                    } => {
                        cancelled_mid_stream = true;
                        break;
                    }
                    next_item = stream.next() => {
                        let Some(item) = next_item else {
                            break;
                        };
                        match item {
                            Ok(LlmDetailedStreamDelta::Base(LlmStreamDelta::ThoughtDelta { delta })) => {
                                self.emit(NormalizedAgentEvent::ThoughtDelta {
                                    turn_id: turn_id.clone(),
                                    delta,
                                }).await;
                            }
                            Ok(LlmDetailedStreamDelta::Base(LlmStreamDelta::TextDelta { delta })) => {
                                assistant_text.push_str(&delta);
                                self.emit(NormalizedAgentEvent::TextDelta {
                                    turn_id: turn_id.clone(),
                                    delta,
                                }).await;
                            }
                            Ok(LlmDetailedStreamDelta::Base(LlmStreamDelta::ToolCallRequested { call })) => {
                                tool_calls.push(call);
                            }
                            Ok(LlmDetailedStreamDelta::Base(LlmStreamDelta::Usage { usage })) => {
                                let cost = if usage.estimated_cost_usd > 0.0 {
                                    usage.estimated_cost_usd
                                } else {
                                    calculate_cost_usd(
                                        &self.providers,
                                        &self.route.provider_id,
                                        &self.route.model_id,
                                        &usage,
                                    )
                                };
                                {
                                    let mut state = self.conversation.lock().await;
                                    state.budget_tracker.record_usage(usage.input_tokens, cost);
                                }
                                let cost_microdollars = usd_to_microdollars(cost);
                                self.emit(NormalizedAgentEvent::UsageReported {
                                    turn_id: Some(turn_id.clone()),
                                    input_tokens: usage.input_tokens,
                                    output_tokens: usage.output_tokens,
                                    cached_input_tokens: None,
                                    cache_creation_input_tokens: None,
                                    cost_microdollars,
                                }).await;
                            }
                            Ok(LlmDetailedStreamDelta::UsageDetailed {
                                usage,
                                cached_input_tokens,
                                cache_creation_input_tokens,
                            }) => {
                                let cost = if usage.estimated_cost_usd > 0.0 {
                                    usage.estimated_cost_usd
                                } else {
                                    calculate_cost_usd(
                                        &self.providers,
                                        &self.route.provider_id,
                                        &self.route.model_id,
                                        &usage,
                                    )
                                };
                                {
                                    let mut state = self.conversation.lock().await;
                                    state.budget_tracker.record_usage(usage.input_tokens, cost);
                                }
                                let cost_microdollars = usd_to_microdollars(cost);
                                self.emit(NormalizedAgentEvent::UsageReported {
                                    turn_id: Some(turn_id.clone()),
                                    input_tokens: usage.input_tokens,
                                    output_tokens: usage.output_tokens,
                                    cached_input_tokens,
                                    cache_creation_input_tokens,
                                    cost_microdollars,
                                }).await;
                            }
                            Ok(LlmDetailedStreamDelta::Base(LlmStreamDelta::Done)) => break,
                            Err(err) => {
                                self.emit_error_and_finish(
                                    &turn_id,
                                    error_code_str(&err),
                                    err.to_string(),
                                ).await;
                                return;
                            }
                        }
                    }
                }
            }

            if cancelled_mid_stream || self.is_cancelled() {
                self.emit_turn_finished(turn_id, TurnStopReason::Cancelled)
                    .await;
                return;
            }

            {
                let mut state = self.conversation.lock().await;
                state.budget_tracker.record_turn();
                state.messages.push(ChatMessage {
                    role: ChatRole::Assistant,
                    content: assistant_text.clone(),
                    tool_calls: tool_calls.clone(),
                    tool_call_id: None,
                    name: None,
                });
            }

            // ツール呼び出しがない場合はターン終了候補（on_stop_check 評価前にステアリングを確認）
            if tool_calls.is_empty() {
                let steered = self.drain_steered_inputs();
                if !steered.is_empty() {
                    self.apply_steered_inputs(steered).await;
                    continue;
                }

                if let Some(hook) =
                    hook_spec_for_event(&self.config.hooks, HookEventKind::OnStopCheck)
                {
                    let hook_input = HookInput {
                        event: HookEventKind::OnStopCheck,
                        session_id: self.session_id.clone(),
                        turn_id: Some(turn_id.clone()),
                        role: self.role.clone(),
                        payload: json!({
                            "final_text": assistant_text,
                            "retries_used": stop_check_ctrl.retries_used(),
                        }),
                    };
                    let outcome = match self
                        .run_cancellable(self.hook_executor.run_hook(hook, &hook_input))
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(HarnessError::Cancelled) => {
                            self.emit_turn_finished(turn_id, TurnStopReason::Cancelled)
                                .await;
                            return;
                        }
                        Err(err) => {
                            self.emit_error_and_finish(
                                &turn_id,
                                "hook_execution_failed",
                                err.to_string(),
                            )
                            .await;
                            return;
                        }
                    };

                    match stop_check_ctrl.evaluate(&outcome) {
                        StopCheckDecision::AllowStop => {
                            if let Some(steered) = self.try_drain_or_close_inbox() {
                                self.apply_steered_inputs(steered).await;
                                continue;
                            }
                            self.emit_turn_finished(turn_id, TurnStopReason::Completed)
                                .await;
                            return;
                        }
                        StopCheckDecision::RetryWithFeedback { attempt, reason } => {
                            let mut state = self.conversation.lock().await;
                            state.messages.push(ChatMessage {
                                role: ChatRole::User,
                                content: format!(
                                    "[on_stop_check rejected attempt {attempt}]: {reason}"
                                ),
                                tool_calls: Vec::new(),
                                tool_call_id: None,
                                name: Some("on_stop_check".to_owned()),
                            });
                            continue;
                        }
                        StopCheckDecision::MaxRetriesExceeded { .. } => {
                            if let Some(steered) = self.try_drain_or_close_inbox() {
                                self.apply_steered_inputs(steered).await;
                                continue;
                            }
                            self.emit_turn_finished(turn_id, TurnStopReason::Completed)
                                .await;
                            return;
                        }
                    }
                }

                if let Some(steered) = self.try_drain_or_close_inbox() {
                    self.apply_steered_inputs(steered).await;
                    continue;
                }
                self.emit_turn_finished(turn_id, TurnStopReason::Completed)
                    .await;
                return;
            }

            // ツール呼び出しを順次実行
            for call in tool_calls {
                if self.is_cancelled() {
                    self.emit_turn_finished(turn_id, TurnStopReason::Cancelled)
                        .await;
                    return;
                }

                match self
                    .execute_single_tool_call(&turn_id, call, &attention_bridge)
                    .await
                {
                    Ok(()) => {}
                    Err(HarnessError::Cancelled) => {
                        self.emit_turn_finished(turn_id, TurnStopReason::Cancelled)
                            .await;
                        return;
                    }
                    Err(err) => {
                        self.emit_error_and_finish(&turn_id, error_code_str(&err), err.to_string())
                            .await;
                        return;
                    }
                }
            }
        }
    }

    async fn maybe_auto_compact(&self, turn_id: &str) -> Result<(), HarnessError> {
        let should_compact = {
            let state = self.conversation.lock().await;
            ContextManager::should_auto_compact(
                &state.messages,
                self.system_prompt_tokens,
                &self.config.context,
            )
        };
        if !should_compact {
            return Ok(());
        }

        if let Some(hook) = hook_spec_for_event(&self.config.hooks, HookEventKind::PreCompact) {
            let msg_count = self.conversation.lock().await.messages.len();
            let input = HookInput {
                event: HookEventKind::PreCompact,
                session_id: self.session_id.clone(),
                turn_id: Some(turn_id.to_owned()),
                role: self.role.clone(),
                payload: json!({
                    "trigger_kind": "auto_threshold",
                    "message_count": msg_count,
                }),
            };
            let outcome = self
                .run_cancellable(self.hook_executor.run_hook(hook, &input))
                .await?;
            if outcome.action == HookAction::Reject {
                return Ok(());
            }
        }

        let (messages_snapshot, scratch_snapshot) = {
            let state = self.conversation.lock().await;
            (state.messages.clone(), state.scratch_files.clone())
        };

        let compactor_route = resolve_compactor_route(&self.config.models);
        let generator = LlmSummaryGenerator::new(Arc::clone(&self.transport));
        let outcome = self
            .run_cancellable(ContextManager::compact(CompactionInput {
                messages: &messages_snapshot,
                system_prompt: &self.system_prompt,
                workspace_root: &self.workspace_root,
                config: &self.config.context,
                compactor_route: &compactor_route,
                summary_generator: Some(&generator),
                custom_instructions: None,
                trigger_kind: CompactionTriggerKind::AutoThreshold,
                session_id: &self.session_id,
                turn_id: Some(turn_id),
                seq_id: 0,
                scratch_files: scratch_snapshot,
            }))
            .await?;

        {
            let mut state = self.conversation.lock().await;
            state.messages = outcome.messages;
            if let Some(usage) = outcome.compactor_usage.as_ref() {
                let cost = if usage.estimated_cost_usd > 0.0 {
                    usage.estimated_cost_usd
                } else {
                    calculate_cost_usd(
                        &self.providers,
                        &compactor_route.provider_id,
                        &compactor_route.model_id,
                        usage,
                    )
                };
                state.budget_tracker.record_usage(usage.input_tokens, cost);
            }
        }

        if let Some(usage) = outcome.compactor_usage {
            self.emit(NormalizedAgentEvent::UsageReported {
                turn_id: Some(turn_id.to_owned()),
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
                cost_microdollars: None,
            })
            .await;
        }

        self.emit(NormalizedAgentEvent::ContextCompacted {
            summary: outcome.record.summary_text.clone(),
        })
        .await;

        if let Some(recorder) = &self.compaction_recorder {
            let _ = recorder.record_compaction(outcome.record).await;
        }

        Ok(())
    }

    async fn check_budget_gate(
        &self,
        turn_id: &str,
        attention_bridge: &dyn AttentionBridge,
    ) -> Result<bool, HarnessError> {
        loop {
            let exceeded = {
                let state = self.conversation.lock().await;
                state.budget_tracker.check_before_model_call()
            };
            let Some(info) = exceeded else {
                return Ok(true);
            };

            let decision = match attention_bridge
                .request_attention(AttentionRequest {
                    turn_id: turn_id.to_owned(),
                    kind: AttentionKind::StageOrBudgetGate,
                    title: "Budget limit reached".to_owned(),
                    reason: info.message.clone(),
                    description: Some(info.message),
                    payload_json: Some(
                        json!({
                            "current": info.current,
                            "limit": info.limit,
                        })
                        .to_string(),
                    ),
                    options: vec![
                        AttentionOption {
                            option_id: "approve".to_owned(),
                            label: "Extend budget".to_owned(),
                            description: Some("Extend budget by one additional window".to_owned()),
                            tone: AttentionOptionTone::ApproveOnce,
                        },
                        AttentionOption {
                            option_id: "approve_always".to_owned(),
                            label: "Disable budget limits".to_owned(),
                            description: Some(
                                "Disable budget limits for the rest of this session".to_owned(),
                            ),
                            tone: AttentionOptionTone::ApproveAlways,
                        },
                        AttentionOption {
                            option_id: "deny".to_owned(),
                            label: "Stop turn".to_owned(),
                            description: Some("Cancel the current turn".to_owned()),
                            tone: AttentionOptionTone::Deny,
                        },
                    ],
                })
                .await
            {
                Ok(d) => d,
                Err(HarnessError::Cancelled) => return Ok(false),
                Err(err) => return Err(err),
            };

            match decision {
                AttentionDecision::Approve => {
                    let mut state = self.conversation.lock().await;
                    state.budget_tracker.extend_window();
                }
                AttentionDecision::ApproveAlways => {
                    let mut state = self.conversation.lock().await;
                    state.budget_tracker.disable_limits();
                }
                AttentionDecision::Deny { .. } => return Ok(false),
                AttentionDecision::SelectOption { option_id } => match option_id.as_str() {
                    "approve" => {
                        let mut state = self.conversation.lock().await;
                        state.budget_tracker.extend_window();
                    }
                    "approve_always" => {
                        let mut state = self.conversation.lock().await;
                        state.budget_tracker.disable_limits();
                    }
                    _ => return Ok(false),
                },
                _ => return Ok(false),
            }
        }
    }

    async fn evaluate_tool_policy(
        &self,
        turn_id: &str,
        call: &ToolCallRequest,
        args_value: &Value,
        attention_bridge: &Arc<dyn AttentionBridge>,
    ) -> Result<Option<ToolExecutionOutput>, HarnessError> {
        let command_arg = args_value.get("command").and_then(Value::as_str);
        let path_arg = args_value
            .get("path")
            .and_then(Value::as_str)
            .or_else(|| args_value.get("cwd").and_then(Value::as_str));

        let target_kind = match &self.target {
            ExecutionTarget::Local { .. } => PolicyTargetKind::Local,
            ExecutionTarget::SshLease { .. } => PolicyTargetKind::SshLease,
        };

        let policy_input = PolicyEvaluationInput {
            tool: &call.tool_name,
            target_kind,
            command: command_arg,
            path: path_arg,
        };
        let base_eval = {
            let state = self.conversation.lock().await;
            state.policy_evaluator.evaluate(&policy_input)
        };
        let policy_eval = apply_permission_mode(self.permission_mode, base_eval, &policy_input);

        match policy_eval.decision {
            PolicyDecision::Deny => {
                let reason = policy_eval
                    .reason
                    .unwrap_or_else(|| format!("tool '{}' denied by policy", call.tool_name));
                Ok(Some(ToolExecutionOutput {
                    call_id: call.call_id.clone(),
                    tool_name: call.tool_name.clone(),
                    content: format!("Error: {reason}"),
                    is_error: true,
                    summary: Some(reason),
                }))
            }
            PolicyDecision::Ask => {
                let reason = policy_eval
                    .reason
                    .unwrap_or_else(|| format!("approval required for tool '{}'", call.tool_name));
                let decision = attention_bridge
                    .request_attention(AttentionRequest {
                        turn_id: turn_id.to_owned(),
                        kind: AttentionKind::ToolApproval,
                        title: format!("Approve tool: {}", call.tool_name),
                        reason: reason.clone(),
                        description: Some(format!("{} {}", call.tool_name, call.arguments_json)),
                        payload_json: Some(
                            json!({
                                "call_id": call.call_id,
                                "tool_name": call.tool_name,
                                "arguments": args_value,
                            })
                            .to_string(),
                        ),
                        options: vec![
                            AttentionOption {
                                option_id: "approve".to_owned(),
                                label: "Approve once".to_owned(),
                                description: None,
                                tone: AttentionOptionTone::ApproveOnce,
                            },
                            AttentionOption {
                                option_id: "approve_always".to_owned(),
                                label: "Approve always".to_owned(),
                                description: None,
                                tone: AttentionOptionTone::ApproveAlways,
                            },
                            AttentionOption {
                                option_id: "deny".to_owned(),
                                label: "Deny".to_owned(),
                                description: None,
                                tone: AttentionOptionTone::Deny,
                            },
                        ],
                    })
                    .await?;

                match decision {
                    AttentionDecision::Approve => Ok(None),
                    AttentionDecision::ApproveAlways => {
                        let mut state = self.conversation.lock().await;
                        state
                            .policy_evaluator
                            .record_approve_always(call.tool_name.clone());
                        Ok(None)
                    }
                    AttentionDecision::Deny { reason } => {
                        let msg = reason
                            .unwrap_or_else(|| format!("tool '{}' denied by user", call.tool_name));
                        Ok(Some(ToolExecutionOutput {
                            call_id: call.call_id.clone(),
                            tool_name: call.tool_name.clone(),
                            content: format!("Error: {msg}"),
                            is_error: true,
                            summary: Some(msg),
                        }))
                    }
                    AttentionDecision::SelectOption { option_id } => match option_id.as_str() {
                        "approve" => Ok(None),
                        "approve_always" => {
                            let mut state = self.conversation.lock().await;
                            state
                                .policy_evaluator
                                .record_approve_always(call.tool_name.clone());
                            Ok(None)
                        }
                        _ => {
                            let msg = format!("tool '{}' denied by user", call.tool_name);
                            Ok(Some(ToolExecutionOutput {
                                call_id: call.call_id.clone(),
                                tool_name: call.tool_name.clone(),
                                content: format!("Error: {msg}"),
                                is_error: true,
                                summary: Some(msg),
                            }))
                        }
                    },
                    _ => {
                        let msg = format!("tool '{}' denied by user", call.tool_name);
                        Ok(Some(ToolExecutionOutput {
                            call_id: call.call_id.clone(),
                            tool_name: call.tool_name.clone(),
                            content: format!("Error: {msg}"),
                            is_error: true,
                            summary: Some(msg),
                        }))
                    }
                }
            }
            PolicyDecision::Allow => Ok(None),
        }
    }

    async fn evaluate_builtin_mcp_access(
        &self,
        call: &ToolCallRequest,
    ) -> Option<ToolExecutionOutput> {
        if !McpFilterPolicy::is_allowed(
            "builtin",
            &call.tool_name,
            &self.config.tools,
            self.role.as_deref(),
        ) {
            let reason = format!(
                "builtin MCP tool '{}' is denied by MCP filter policy",
                call.tool_name
            );
            return Some(ToolExecutionOutput {
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                content: format!("Error: {reason}"),
                is_error: true,
                summary: Some(reason),
            });
        }

        let target_kind = match &self.target {
            ExecutionTarget::Local { .. } => PolicyTargetKind::Local,
            ExecutionTarget::SshLease { .. } => PolicyTargetKind::SshLease,
        };
        let policy_eval = {
            let state = self.conversation.lock().await;
            state.policy_evaluator.evaluate(&PolicyEvaluationInput {
                tool: &call.tool_name,
                target_kind,
                command: None,
                path: None,
            })
        };
        if policy_eval.decision == PolicyDecision::Deny {
            let reason = policy_eval
                .reason
                .unwrap_or_else(|| format!("tool '{}' denied by policy", call.tool_name));
            Some(ToolExecutionOutput {
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                content: format!("Error: {reason}"),
                is_error: true,
                summary: Some(reason),
            })
        } else {
            None
        }
    }

    async fn execute_single_tool_call(
        &self,
        turn_id: &str,
        mut call: ToolCallRequest,
        attention_bridge: &Arc<dyn AttentionBridge>,
    ) -> Result<(), HarnessError> {
        self.emit(NormalizedAgentEvent::ToolCallRequested {
            turn_id: turn_id.to_owned(),
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            arguments_json: call.arguments_json.clone(),
        })
        .await;

        let is_builtin_mcp = self
            .builtin_mcp_bridge
            .as_ref()
            .is_some_and(|bridge| bridge.handles_tool(&call.tool_name));

        let mut args_value: Value =
            serde_json::from_str(&call.arguments_json).unwrap_or(Value::Null);
        // 内蔵 DB MCP ツール（nexum_db_schema / nexum_db_query）は McpFilterPolicy を適用した上で、
        // 固有の SQL 承認ゲートを持つため汎用 PolicyDecision::Ask による二重承認カード起票を回避する（Deny ルールのみ適用）。
        let mut blocked_output = if is_builtin_mcp {
            self.evaluate_builtin_mcp_access(&call).await
        } else {
            self.evaluate_tool_policy(turn_id, &call, &args_value, attention_bridge)
                .await?
        };

        // 軸 5: pre_tool_use フック（ポリシー通過時のみ実行）
        if blocked_output.is_none()
            && let Some(hook) = hook_spec_for_event(&self.config.hooks, HookEventKind::PreToolUse)
        {
            let hook_input = HookInput {
                event: HookEventKind::PreToolUse,
                session_id: self.session_id.clone(),
                turn_id: Some(turn_id.to_owned()),
                role: self.role.clone(),
                payload: json!({
                    "call_id": call.call_id,
                    "tool_name": call.tool_name,
                    "arguments": args_value,
                }),
            };
            let outcome = self
                .run_cancellable(self.hook_executor.run_hook(hook, &hook_input))
                .await?;
            match outcome.action {
                HookAction::Reject => {
                    let reason = outcome.reject_reason.unwrap_or_else(|| {
                        format!("pre_tool_use hook rejected tool '{}'", call.tool_name)
                    });
                    blocked_output = Some(ToolExecutionOutput {
                        call_id: call.call_id.clone(),
                        tool_name: call.tool_name.clone(),
                        content: format!("Error: {reason}"),
                        is_error: true,
                        summary: Some(reason),
                    });
                }
                HookAction::Modify => {
                    if let Some(modified) = outcome.modified_payload {
                        let new_args = modified.get("arguments").cloned().unwrap_or(modified);
                        args_value = new_args;
                        call.arguments_json =
                            serde_json::to_string(&args_value).unwrap_or_else(|_| "{}".to_owned());
                        // 引数書き換え後はポリシーを再評価して権限昇格を防止する
                        blocked_output = if is_builtin_mcp {
                            self.evaluate_builtin_mcp_access(&call).await
                        } else {
                            self.evaluate_tool_policy(turn_id, &call, &args_value, attention_bridge)
                                .await?
                        };
                    }
                }
                HookAction::Continue => {}
            }
        }

        // 軸 3: ネイティブ 7 ツール・内蔵 MCP・外部 MCP ツール実行
        let tool_was_executed = blocked_output.is_none();
        let mut raw_output = if let Some(blocked) = blocked_output {
            blocked
        } else if is_builtin_mcp && let Some(bridge) = &self.builtin_mcp_bridge {
            match self
                .run_cancellable(bridge.call_tool(
                    &call.tool_name,
                    &call.call_id,
                    args_value.clone(),
                    Some(&self.session_id),
                ))
                .await
            {
                Ok(out) => out,
                Err(HarnessError::Cancelled) => return Err(HarnessError::Cancelled),
                Err(HarnessError::LeaseFencingRejected(msg)) => {
                    return Err(HarnessError::LeaseFencingRejected(msg));
                }
                Err(err) => ToolExecutionOutput {
                    call_id: call.call_id.clone(),
                    tool_name: call.tool_name.clone(),
                    content: format!("Error: {err}"),
                    is_error: true,
                    summary: Some(err.to_string()),
                },
            }
        } else if let Some((server_id, tool_name)) = parse_mcp_tool_name(&call.tool_name) {
            match self
                .run_cancellable(self.mcp_pool.call_mcp_tool(
                    server_id,
                    tool_name,
                    &call.call_id,
                    args_value.clone(),
                ))
                .await
            {
                Ok(out) => out,
                Err(HarnessError::Cancelled) => return Err(HarnessError::Cancelled),
                Err(err) => ToolExecutionOutput {
                    call_id: call.call_id.clone(),
                    tool_name: call.tool_name.clone(),
                    content: format!("Error: {err}"),
                    is_error: true,
                    summary: Some(err.to_string()),
                },
            }
        } else {
            let scratch_dir =
                ScratchOffloader::session_scratch_dir(&self.data_dir, &self.session_id);
            let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<(String, String)>();
            let event_tx_for_delta = self.event_tx.clone();
            let turn_id_for_delta = turn_id.to_owned();
            let delta_forwarder = tokio::spawn(async move {
                while let Some((call_id, delta)) = delta_rx.recv().await {
                    let _ = event_tx_for_delta
                        .send(NormalizedAgentEvent::ToolCallOutputDelta {
                            turn_id: turn_id_for_delta.clone(),
                            call_id,
                            delta,
                        })
                        .await;
                }
            });

            let wrapped_spawner: Option<Arc<dyn SubagentSpawner>> =
                self.subagent_spawner.as_ref().map(|inner| {
                    Arc::new(EmittingSubagentSpawner {
                        inner: Arc::clone(inner),
                        event_tx: self.event_tx.clone(),
                    }) as Arc<dyn SubagentSpawner>
                });

            let attachments_dir = if is_valid_session_id_segment(&self.session_id) {
                Some(self.data_dir.join("attachments").join(&self.session_id))
            } else {
                None
            };
            let tool_ctx = ToolExecutionContext {
                workspace_root: self.workspace_root.clone(),
                working_dir: self.working_dir.clone(),
                target: self.target.clone(),
                scratch_dir: Some(scratch_dir),
                attachments_dir,
                attention_bridge: Some(Arc::clone(attention_bridge)),
                subagent_spawner: wrapped_spawner,
                output_delta_tx: Some(delta_tx),
                turn_id: Some(turn_id.to_owned()),
                remote_exec_port: self.remote_exec_port.clone(),
                lease_scope: None,
                tracked_pids: Some(Arc::clone(&self.active_subprocesses)),
            };
            let executor = BuiltinToolExecutor::new(tool_ctx, self.effective_builtin_tools.clone());
            let exec_result = self
                .run_cancellable(executor.execute_tool(call.clone()))
                .await;
            drop(executor);
            let _ = delta_forwarder.await;

            match exec_result {
                Ok(out) => out,
                Err(HarnessError::Cancelled) => return Err(HarnessError::Cancelled),
                Err(HarnessError::LeaseFencingRejected(msg)) => {
                    return Err(HarnessError::LeaseFencingRejected(msg));
                }
                Err(err) => ToolExecutionOutput {
                    call_id: call.call_id.clone(),
                    tool_name: call.tool_name.clone(),
                    content: format!("Error: {err}"),
                    is_error: true,
                    summary: Some(err.to_string()),
                },
            }
        };

        // 軸 5: post_tool_use フック（実際にツールを実行した場合のみ呼び出し、Reject/Modify を反映）
        if tool_was_executed
            && let Some(hook) = hook_spec_for_event(&self.config.hooks, HookEventKind::PostToolUse)
        {
            let will_truncate = (raw_output.content.len() as u64)
                > self.config.context.max_tool_output_bytes
                || u32::try_from(raw_output.content.lines().count()).unwrap_or(u32::MAX)
                    > self.config.context.max_tool_output_lines;
            let hook_input = HookInput {
                event: HookEventKind::PostToolUse,
                session_id: self.session_id.clone(),
                turn_id: Some(turn_id.to_owned()),
                role: self.role.clone(),
                payload: json!({
                    "call_id": call.call_id,
                    "tool_name": call.tool_name,
                    "content": raw_output.content,
                    "is_error": raw_output.is_error,
                    "summary": raw_output.summary,
                    "truncated": will_truncate,
                }),
            };
            let outcome = self
                .run_cancellable(self.hook_executor.run_hook(hook, &hook_input))
                .await?;
            match outcome.action {
                HookAction::Reject => {
                    let reason = outcome.reject_reason.unwrap_or_else(|| {
                        format!(
                            "post_tool_use hook rejected tool '{}' output",
                            call.tool_name
                        )
                    });
                    raw_output.content = format!("Error: {reason}");
                    raw_output.is_error = true;
                    raw_output.summary = Some(reason);
                }
                HookAction::Modify => {
                    if let Some(modified) = outcome.modified_payload {
                        if let Some(new_content) = modified
                            .get("content")
                            .and_then(Value::as_str)
                            .or_else(|| modified.as_str())
                        {
                            raw_output.content = new_content.to_owned();
                        }
                        if let Some(new_summary) = modified.get("summary").and_then(Value::as_str) {
                            raw_output.summary = Some(new_summary.to_owned());
                        }
                    }
                }
                HookAction::Continue => {}
            }
        }

        // 軸 2: 長大ツール出力のワークスペース外スクラッチ退避
        let offload = ScratchOffloader::offload_tool_output(
            &self.data_dir,
            &self.session_id,
            &call.call_id,
            &call.tool_name,
            &raw_output.content,
            &self.config.context,
        )?;

        if let Some(scratch_ref) = offload.offloaded {
            let mut state = self.conversation.lock().await;
            state.scratch_files.push(scratch_ref);
        }

        self.emit(NormalizedAgentEvent::ToolCallCompleted {
            turn_id: turn_id.to_owned(),
            call_id: call.call_id.clone(),
            is_error: raw_output.is_error,
            summary: raw_output.summary.clone(),
        })
        .await;

        {
            let mut state = self.conversation.lock().await;
            state.messages.push(ChatMessage {
                role: ChatRole::Tool,
                content: offload.model_content,
                tool_calls: Vec::new(),
                tool_call_id: Some(call.call_id),
                name: Some(call.tool_name),
            });
        }

        Ok(())
    }
}

fn error_code_str(err: &HarnessError) -> &'static str {
    match err {
        HarnessError::InvalidConfig(_) => "invalid_harness_config",
        HarnessError::InvalidWorkflowDag(_) => "invalid_workflow_dag",
        HarnessError::AuthBoundaryViolation(_) => "auth_boundary_violation",
        HarnessError::SecretStoreUnavailable(_) => "secret_store_unavailable",
        HarnessError::SecretNotConfigured(_) => "secret_not_configured",
        HarnessError::PathDenied(_) => "path_denied",
        HarnessError::UnsupportedTarget(_) => "unsupported_target",
        HarnessError::LeaseFencingRejected(_) => "lease_fencing_rejected",
        HarnessError::HookExecutionFailed(_) => "hook_execution_failed",
        HarnessError::ToolExecutionFailed(_)
        | HarnessError::McpError(_)
        | HarnessError::LlmError(_)
        | HarnessError::Cancelled
        | HarnessError::Io(_)
        | HarnessError::Internal(_) => "internal_error",
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;

    use nexum_contracts::{RoleToolsOverride, ToolsAxisConfig};
    use nexum_core::presets::load_builtin_providers;
    use nexum_core::secrets::InMemorySecretStore;

    use super::*;
    use crate::llm::LlmDeltaStream;
    use crate::ports::{LlmTokenUsage, ToolDefinition};

    struct StubDbMcpBridge {
        call_count: AtomicUsize,
    }

    impl StubDbMcpBridge {
        fn new() -> Self {
            Self {
                call_count: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl BuiltinMcpToolBridge for StubDbMcpBridge {
        fn tool_definitions(&self) -> Vec<ToolDefinition> {
            vec![
                ToolDefinition {
                    name: "nexum_db_schema".to_owned(),
                    description: "inspect schema".to_owned(),
                    input_schema: json!({"type": "object"}),
                },
                ToolDefinition {
                    name: "nexum_db_query".to_owned(),
                    description: "run query".to_owned(),
                    input_schema: json!({"type": "object"}),
                },
            ]
        }

        fn handles_tool(&self, tool_name: &str) -> bool {
            matches!(tool_name, "nexum_db_schema" | "nexum_db_query")
        }

        async fn call_tool(
            &self,
            tool_name: &str,
            call_id: &str,
            _arguments: Value,
            _session_id: Option<&str>,
        ) -> Result<ToolExecutionOutput, HarnessError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: tool_name.to_owned(),
                content: "ok".to_owned(),
                is_error: false,
                summary: Some("ok".to_owned()),
            })
        }
    }

    struct CapturingDbToolTransport {
        seen_tool_names: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
        requested_tool: String,
        step: std::sync::Mutex<usize>,
    }

    #[async_trait]
    impl LlmTransport for CapturingDbToolTransport {
        async fn stream_chat(
            &self,
            request: LlmChatRequest,
        ) -> Result<LlmDeltaStream, HarnessError> {
            self.seen_tool_names
                .lock()
                .unwrap()
                .push(request.tools.iter().map(|t| t.name.clone()).collect());
            let step = {
                let mut g = self.step.lock().unwrap();
                let cur = *g;
                *g += 1;
                cur
            };
            let deltas = if step == 0 {
                vec![
                    LlmStreamDelta::ToolCallRequested {
                        call: ToolCallRequest {
                            call_id: "call_db_1".to_owned(),
                            tool_name: self.requested_tool.clone(),
                            arguments_json: "{}".to_owned(),
                        },
                    },
                    LlmStreamDelta::Usage {
                        usage: LlmTokenUsage {
                            input_tokens: 1,
                            output_tokens: 1,
                            estimated_cost_usd: 0.0,
                        },
                    },
                    LlmStreamDelta::Done,
                ]
            } else {
                vec![
                    LlmStreamDelta::TextDelta {
                        delta: "done".to_owned(),
                    },
                    LlmStreamDelta::Done,
                ]
            };
            Ok(Box::pin(futures_util::stream::iter(
                deltas.into_iter().map(Ok),
            )))
        }
    }

    #[test]
    fn 内蔵db_mcpツールにmcp_filter_policyがツール名単体およびロール別で適用される() {
        let mut roles = BTreeMap::new();
        roles.insert(
            "no_mcp".to_owned(),
            RoleToolsOverride {
                builtin: None,
                mcp_allow: Some(vec![]),
                mcp_deny: vec![],
            },
        );
        let cfg = ToolsAxisConfig {
            mcp_allow: vec!["*".to_owned()],
            mcp_deny: vec!["*nexum_db_query*".to_owned()],
            roles,
            ..ToolsAxisConfig::default()
        };

        assert!(McpFilterPolicy::is_allowed(
            "builtin",
            "nexum_db_schema",
            &cfg,
            None
        ));
        assert!(!McpFilterPolicy::is_allowed(
            "builtin",
            "nexum_db_query",
            &cfg,
            None
        ));
        assert!(!McpFilterPolicy::is_allowed(
            "builtin",
            "nexum_db_schema",
            &cfg,
            Some("no_mcp")
        ));
        assert!(!McpFilterPolicy::is_allowed(
            "builtin",
            "nexum_db_query",
            &cfg,
            Some("no_mcp")
        ));
    }

    #[tokio::test]
    async fn harness実行時にmcp_denyとrole_mcp_allow空配列が内蔵db_mcpツールを公開と実行の両面で拒否する()
     {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let ws = tmp.path().join("ws");
        let data_dir = tmp.path().join("data");
        let harnesses_dir = crate::config::workspace_harnesses_dir(&ws);
        std::fs::create_dir_all(&harnesses_dir).expect("create harnesses dir");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");

        // ケース 1: tools.mcp_deny = ["*"]
        let deny_all_toml = r#"
schema_version = 1
name = "deny_all_db"
display_name = "Deny All DB"
description = "test"

[tools]
mcp_allow = ["*"]
mcp_deny = ["*"]
"#;
        std::fs::write(harnesses_dir.join("deny_all_db.toml"), deny_all_toml)
            .expect("write deny_all_db.toml");

        // ケース 2: ロール locked で mcp_allow = []
        let role_locked_toml = r#"
schema_version = 1
name = "role_locked_db"
display_name = "Role Locked DB"
description = "test"

[tools]
mcp_allow = ["*"]
mcp_deny = []

[tools.roles.locked]
mcp_allow = []
"#;
        std::fs::write(harnesses_dir.join("role_locked_db.toml"), role_locked_toml)
            .expect("write role_locked_db.toml");

        for (harness_name, role, tool_name) in [
            ("deny_all_db", None, "nexum_db_schema"),
            (
                "role_locked_db",
                Some("locked".to_owned()),
                "nexum_db_query",
            ),
        ] {
            let secrets = Arc::new(InMemorySecretStore::new());
            secrets
                .set_provider_key("openai", "sk-test-dummy".into())
                .expect("set key");
            let seen_tools = Arc::new(std::sync::Mutex::new(Vec::new()));
            let transport = Arc::new(CapturingDbToolTransport {
                seen_tool_names: Arc::clone(&seen_tools),
                requested_tool: tool_name.to_owned(),
                step: std::sync::Mutex::new(0),
            });
            let bridge = Arc::new(StubDbMcpBridge::new());
            let driver = NexumHarnessDriver::new(
                data_dir.clone(),
                secrets,
                load_builtin_providers(),
                transport,
            )
            .with_builtin_mcp_bridge(Arc::clone(&bridge) as Arc<dyn BuiltinMcpToolBridge>);

            let (tx, mut rx) = mpsc::channel(64);
            let live = driver
                .start_session(
                    SessionStartSpec {
                        reasoning_effort: None,
                        session_id: format!("ses_{harness_name}"),
                        driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
                        target: ExecutionTarget::Local {
                            working_dir: ws.to_string_lossy().into_owned(),
                        },
                        resume_external_id: None,
                        fork_session: false,
                        model_override: None,
                        harness_name: Some(harness_name.to_owned()),
                        harness_role: role,
                        permission_mode: nexum_contracts::PermissionMode::default(),
                    },
                    tx,
                )
                .await
                .expect("start_session");

            live.send_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: format!("turn_{harness_name}"),
                prompt: "run db tool".to_owned(),
                permission_mode: nexum_contracts::PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect("send_turn");

            let mut saw_tool_error = false;
            while let Some(ev) = rx.recv().await {
                match ev {
                    NormalizedAgentEvent::ToolCallCompleted {
                        call_id, is_error, ..
                    } if call_id == "call_db_1" => {
                        assert!(is_error, "{harness_name} must reject {tool_name}");
                        saw_tool_error = true;
                    }
                    NormalizedAgentEvent::TurnFinished { .. } => break,
                    _ => {}
                }
            }
            live.shutdown().await.expect("shutdown");

            assert!(saw_tool_error, "{harness_name} should complete with error");
            assert_eq!(
                bridge.call_count.load(Ordering::SeqCst),
                0,
                "blocked builtin MCP tool must never reach bridge.call_tool"
            );
            let advertised = seen_tools.lock().unwrap();
            assert!(!advertised.is_empty());
            assert!(
                !advertised[0]
                    .iter()
                    .any(|n| n == "nexum_db_schema" || n == "nexum_db_query"),
                "denied builtin MCP tools must not be advertised to LLM: {:?}",
                advertised[0]
            );
        }
    }

    struct CapturingOneshotTransport {
        seen_requests: Arc<std::sync::Mutex<Vec<LlmChatRequest>>>,
        response_text: String,
    }

    #[async_trait]
    impl LlmTransport for CapturingOneshotTransport {
        async fn stream_chat(
            &self,
            request: LlmChatRequest,
        ) -> Result<LlmDeltaStream, HarnessError> {
            self.seen_requests.lock().unwrap().push(request);
            let deltas = vec![
                LlmStreamDelta::TextDelta {
                    delta: self.response_text.clone(),
                },
                LlmStreamDelta::Usage {
                    usage: LlmTokenUsage {
                        input_tokens: 42,
                        output_tokens: 18,
                        estimated_cost_usd: 0.0,
                    },
                },
                LlmStreamDelta::Done,
            ];
            Ok(Box::pin(futures_util::stream::iter(
                deltas.into_iter().map(Ok),
            )))
        }
    }

    #[tokio::test]
    async fn complete_oneshot_minimalがツール無し320トークン上限で1往復完了しagents_mdやフックを起動しない()
     {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let ws = tmp.path().join("ws");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&ws).expect("create ws");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");
        // AGENTS.md が存在しても読み込まれないことを検証する
        std::fs::write(ws.join("AGENTS.md"), "SECRET_AGENTS_MD_MARKER_DO_NOT_LOAD")
            .expect("write AGENTS.md");

        let secrets = Arc::new(InMemorySecretStore::new());
        secrets
            .set_provider_key("openai", "sk-test-oneshot".into())
            .expect("set key");

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = Arc::new(CapturingOneshotTransport {
            seen_requests: Arc::clone(&seen),
            response_text: r#"{"expansion":"Branch Coverage","summary":"分岐網羅"}"#.to_owned(),
        });
        let driver =
            NexumHarnessDriver::new(data_dir, secrets, load_builtin_providers(), transport);

        let res = driver
            .complete_oneshot_minimal(
                Some(&ws),
                None,
                Some("openai::gpt-4.1-mini"),
                "Return JSON only.",
                "Explain C1",
                None,
            )
            .await
            .expect("complete_oneshot_minimal");

        assert!(res.text.contains("Branch Coverage"));
        assert_eq!(res.model_used, "openai::gpt-4.1-mini");
        assert_eq!(res.input_tokens, Some(42));
        assert_eq!(res.output_tokens, Some(18));

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].tools.is_empty(), "tools must be empty");
        assert_eq!(requests[0].max_output_tokens, Some(320));
        assert_eq!(requests[0].system_prompt, "Return JSON only.");
        assert!(
            !requests[0]
                .system_prompt
                .contains("SECRET_AGENTS_MD_MARKER_DO_NOT_LOAD"),
            "AGENTS.md must not be loaded"
        );
    }

    #[tokio::test]
    async fn complete_oneshot_minimalがキー未設定と非ループバックnone_local_onlyを事前検証で拒否する()
     {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let ws = tmp.path().join("ws");
        let data_dir = tmp.path().join("data");
        let harnesses_dir = crate::config::workspace_harnesses_dir(&ws);
        std::fs::create_dir_all(&harnesses_dir).expect("create harnesses dir");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");

        // 非ループバック endpoint を指定した ollama ハーネス
        let bad_local_toml = r#"
schema_version = 1
name = "bad_ollama"
display_name = "Bad Ollama"
description = "test"

[models.primary]
provider_id = "ollama"
model_id = "llama3.2"
endpoint = "https://remote.example.com/v1"
"#;
        std::fs::write(harnesses_dir.join("bad_ollama.toml"), bad_local_toml)
            .expect("write bad_ollama.toml");

        let secrets = Arc::new(InMemorySecretStore::new());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = Arc::new(CapturingOneshotTransport {
            seen_requests: Arc::clone(&seen),
            response_text: "never".to_owned(),
        });
        let driver =
            NexumHarnessDriver::new(data_dir, secrets, load_builtin_providers(), transport);

        // 1. API キー未設定 -> SecretNotConfigured
        let err_missing = driver
            .complete_oneshot_minimal(
                Some(&ws),
                None,
                Some("openai::gpt-4.1-mini"),
                "sys",
                "user",
                None,
            )
            .await
            .expect_err("must fail without secret");
        assert_eq!(
            err_missing.error_code(),
            nexum_contracts::ErrorCode::SecretNotConfigured
        );

        // 2. NoneLocalOnly 非ループバック -> AuthBoundaryViolation
        let err_non_loopback = driver
            .complete_oneshot_minimal(Some(&ws), Some("bad_ollama"), None, "sys", "user", None)
            .await
            .expect_err("must reject non-loopback endpoint");
        assert_eq!(
            err_non_loopback.error_code(),
            nexum_contracts::ErrorCode::AuthBoundaryViolation
        );

        assert!(
            seen.lock().unwrap().is_empty(),
            "transport must not be called when preflight check fails"
        );
    }

    #[test]
    fn session_id検証とmicrodollar上限境界を検証する() {
        assert!(is_valid_session_id_segment("ses_0123456789abcdef"));
        assert!(is_valid_session_id_segment("session-A_1"));
        assert!(!is_valid_session_id_segment(""));
        assert!(!is_valid_session_id_segment("../other"));
        assert!(!is_valid_session_id_segment("a/b"));
        assert!(!is_valid_session_id_segment("a\\b"));
        assert!(!is_valid_session_id_segment("ses id"));

        // u64::MAX as f64 相当の巨大値はオーバーフロー防止のため None を返す
        assert_eq!(usd_to_microdollars(1.25), Some(1_250_000));
        assert_eq!(usd_to_microdollars(f64::MAX), None);
        assert_eq!(usd_to_microdollars((u64::MAX as f64) / 1_000_000.0), None);
    }

    #[test]
    fn capabilitiesのsupports_mid_turn_steerがtrueを返す() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let secrets = Arc::new(InMemorySecretStore::new());
        let transport = Arc::new(CapturingOneshotTransport {
            seen_requests: Arc::new(std::sync::Mutex::new(Vec::new())),
            response_text: "ok".to_owned(),
        });
        let driver = NexumHarnessDriver::new(
            tmp.path().to_path_buf(),
            secrets,
            load_builtin_providers(),
            transport,
        );
        assert!(driver.capabilities().supports_mid_turn_steer);
    }

    struct SteerToolTestBridge {
        first_call_started: Arc<tokio::sync::Notify>,
        allow_first_call_finish: Arc<tokio::sync::Notify>,
        call_index: AtomicUsize,
    }

    #[async_trait]
    impl BuiltinMcpToolBridge for SteerToolTestBridge {
        fn tool_definitions(&self) -> Vec<ToolDefinition> {
            vec![ToolDefinition {
                name: "nexum_db_schema".to_owned(),
                description: "inspect schema".to_owned(),
                input_schema: json!({"type": "object"}),
            }]
        }

        fn handles_tool(&self, tool_name: &str) -> bool {
            tool_name == "nexum_db_schema"
        }

        async fn call_tool(
            &self,
            tool_name: &str,
            call_id: &str,
            _arguments: Value,
            _session_id: Option<&str>,
        ) -> Result<ToolExecutionOutput, HarnessError> {
            let idx = self.call_index.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                self.first_call_started.notify_one();
                self.allow_first_call_finish.notified().await;
            }
            Ok(ToolExecutionOutput {
                call_id: call_id.to_owned(),
                tool_name: tool_name.to_owned(),
                content: format!("result_{call_id}"),
                is_error: false,
                summary: None,
            })
        }
    }

    struct MultiToolSteerTransport {
        seen_messages: Arc<std::sync::Mutex<Vec<Vec<ChatMessage>>>>,
        step: std::sync::Mutex<usize>,
    }

    #[async_trait]
    impl LlmTransport for MultiToolSteerTransport {
        async fn stream_chat(
            &self,
            request: LlmChatRequest,
        ) -> Result<LlmDeltaStream, HarnessError> {
            self.seen_messages.lock().unwrap().push(request.messages);
            let step = {
                let mut g = self.step.lock().unwrap();
                let cur = *g;
                *g += 1;
                cur
            };
            let deltas = if step == 0 {
                vec![
                    LlmStreamDelta::ToolCallRequested {
                        call: ToolCallRequest {
                            call_id: "call_1".to_owned(),
                            tool_name: "nexum_db_schema".to_owned(),
                            arguments_json: "{}".to_owned(),
                        },
                    },
                    LlmStreamDelta::ToolCallRequested {
                        call: ToolCallRequest {
                            call_id: "call_2".to_owned(),
                            tool_name: "nexum_db_schema".to_owned(),
                            arguments_json: "{}".to_owned(),
                        },
                    },
                    LlmStreamDelta::Done,
                ]
            } else {
                vec![
                    LlmStreamDelta::TextDelta {
                        delta: "all done".to_owned(),
                    },
                    LlmStreamDelta::Done,
                ]
            };
            Ok(Box::pin(futures_util::stream::iter(
                deltas.into_iter().map(Ok),
            )))
        }
    }

    #[tokio::test]
    async fn 複数ツール実行中のsteer_turnが全tool結果直後にuserメッセージとして次llmステップへ渡される()
     {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let ws = tmp.path().join("ws");
        let data_dir = tmp.path().join("data");
        let harnesses_dir = crate::config::workspace_harnesses_dir(&ws);
        std::fs::create_dir_all(&harnesses_dir).expect("create harnesses dir");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");

        let harness_toml = r#"
schema_version = 1
name = "steer_tool_test"
display_name = "Steer Tool Test"
description = "test"

[tools]
mcp_allow = ["*"]
"#;
        std::fs::write(harnesses_dir.join("steer_tool_test.toml"), harness_toml)
            .expect("write harness");

        let secrets = Arc::new(InMemorySecretStore::new());
        secrets
            .set_provider_key("openai", "sk-test-steer".into())
            .expect("set key");

        let seen_messages = Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = Arc::new(MultiToolSteerTransport {
            seen_messages: Arc::clone(&seen_messages),
            step: std::sync::Mutex::new(0),
        });
        let first_call_started = Arc::new(tokio::sync::Notify::new());
        let allow_first_call_finish = Arc::new(tokio::sync::Notify::new());
        let bridge = Arc::new(SteerToolTestBridge {
            first_call_started: Arc::clone(&first_call_started),
            allow_first_call_finish: Arc::clone(&allow_first_call_finish),
            call_index: AtomicUsize::new(0),
        });

        let driver =
            NexumHarnessDriver::new(data_dir, secrets, load_builtin_providers(), transport)
                .with_builtin_mcp_bridge(bridge);

        let (tx, mut rx) = mpsc::channel(64);
        let live = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "ses_steer_multi_tool".to_owned(),
                    driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: ws.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: Some("steer_tool_test".to_owned()),
                    harness_role: None,
                    permission_mode: PermissionMode::default(),
                },
                tx,
            )
            .await
            .expect("start_session");

        live.send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_steer_1".to_owned(),
            prompt: "run two tools".to_owned(),
            permission_mode: PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send_turn");

        // 1 つ目のツール実行中に steer_turn を注入し、その後にツール完了を許可する
        first_call_started.notified().await;
        live.steer_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_steer_1".to_owned(),
            prompt: "steered mid-tool-batch".to_owned(),
            permission_mode: PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("steer_turn during tool execution");
        allow_first_call_finish.notify_one();

        let mut finished_reason = None;
        while let Some(ev) = rx.recv().await {
            if let NormalizedAgentEvent::TurnFinished { stop_reason, .. } = ev {
                finished_reason = Some(stop_reason);
                break;
            }
        }
        assert_eq!(finished_reason, Some(TurnStopReason::Completed));

        {
            let recorded = seen_messages.lock().unwrap();
            assert_eq!(recorded.len(), 2, "must execute 2 LLM steps");
            let step2_msgs = &recorded[1];
            assert_eq!(step2_msgs.len(), 5);
            assert_eq!(step2_msgs[0].role, ChatRole::User);
            assert_eq!(step2_msgs[0].content, "run two tools");
            assert_eq!(step2_msgs[1].role, ChatRole::Assistant);
            assert_eq!(step2_msgs[1].tool_calls.len(), 2);
            assert_eq!(step2_msgs[2].role, ChatRole::Tool);
            assert_eq!(step2_msgs[2].tool_call_id.as_deref(), Some("call_1"));
            assert_eq!(step2_msgs[3].role, ChatRole::Tool);
            assert_eq!(step2_msgs[3].tool_call_id.as_deref(), Some("call_2"));
            assert_eq!(step2_msgs[4].role, ChatRole::User);
            assert_eq!(step2_msgs[4].content, "steered mid-tool-batch");
        }

        live.shutdown().await.expect("shutdown");
    }

    struct MidStreamSteerTransport {
        seen_messages: Arc<std::sync::Mutex<Vec<Vec<ChatMessage>>>>,
        step: std::sync::Mutex<usize>,
        streaming_started: Arc<tokio::sync::Notify>,
        allow_stream_done: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl LlmTransport for MidStreamSteerTransport {
        async fn stream_chat(
            &self,
            request: LlmChatRequest,
        ) -> Result<LlmDeltaStream, HarnessError> {
            self.seen_messages.lock().unwrap().push(request.messages);
            let step = {
                let mut g = self.step.lock().unwrap();
                let cur = *g;
                *g += 1;
                cur
            };

            if step == 0 {
                let started = Arc::clone(&self.streaming_started);
                let allow_done = Arc::clone(&self.allow_stream_done);
                let stream = futures_util::stream::unfold(0u8, move |phase| {
                    let started = Arc::clone(&started);
                    let allow_done = Arc::clone(&allow_done);
                    async move {
                        match phase {
                            0 => Some((
                                Ok(LlmStreamDelta::TextDelta {
                                    delta: "first answer".to_owned(),
                                }),
                                1,
                            )),
                            1 => {
                                started.notify_one();
                                allow_done.notified().await;
                                Some((Ok(LlmStreamDelta::Done), 2))
                            }
                            _ => None,
                        }
                    }
                });
                Ok(Box::pin(stream))
            } else {
                let deltas = vec![
                    LlmStreamDelta::TextDelta {
                        delta: "second answer".to_owned(),
                    },
                    LlmStreamDelta::Done,
                ];
                Ok(Box::pin(futures_util::stream::iter(
                    deltas.into_iter().map(Ok),
                )))
            }
        }
    }

    #[tokio::test]
    async fn ツール無しストリーミング中のsteer_turnがターンを閉じず次llmステップへ継続する() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let ws = tmp.path().join("ws");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&ws).expect("create ws");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");

        let secrets = Arc::new(InMemorySecretStore::new());
        secrets
            .set_provider_key("openai", "sk-test-stream-steer".into())
            .expect("set key");

        let seen_messages = Arc::new(std::sync::Mutex::new(Vec::new()));
        let streaming_started = Arc::new(tokio::sync::Notify::new());
        let allow_stream_done = Arc::new(tokio::sync::Notify::new());
        let transport = Arc::new(MidStreamSteerTransport {
            seen_messages: Arc::clone(&seen_messages),
            step: std::sync::Mutex::new(0),
            streaming_started: Arc::clone(&streaming_started),
            allow_stream_done: Arc::clone(&allow_stream_done),
        });
        let driver =
            NexumHarnessDriver::new(data_dir, secrets, load_builtin_providers(), transport);

        let (tx, mut rx) = mpsc::channel(64);
        let live = driver
            .start_session(
                SessionStartSpec {
                    reasoning_effort: None,
                    session_id: "ses_steer_mid_stream".to_owned(),
                    driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
                    target: ExecutionTarget::Local {
                        working_dir: ws.to_string_lossy().into_owned(),
                    },
                    resume_external_id: None,
                    fork_session: false,
                    model_override: None,
                    harness_name: None,
                    harness_role: None,
                    permission_mode: PermissionMode::default(),
                },
                tx,
            )
            .await
            .expect("start_session");

        // ターン開始前の steer_turn は InvalidState
        let pre_err = live
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_none".to_owned(),
                prompt: "too early".to_owned(),
                permission_mode: PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect_err("steer before turn must fail");
        assert!(matches!(pre_err, DriverError::InvalidState(_)));

        live.send_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_stream_1".to_owned(),
            prompt: "initial question".to_owned(),
            permission_mode: PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("send_turn");

        streaming_started.notified().await;
        live.steer_turn(DriverTurnInput {
            reasoning_effort: None,
            turn_id: "turn_stream_1".to_owned(),
            prompt: "follow-up steer".to_owned(),
            permission_mode: PermissionMode::default(),
            attachments: Vec::new(),
        })
        .await
        .expect("steer_turn mid-stream");
        allow_stream_done.notify_one();

        let mut finished_count = 0usize;
        let mut collected_text = String::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                NormalizedAgentEvent::TextDelta { delta, .. } => collected_text.push_str(&delta),
                NormalizedAgentEvent::TurnFinished { stop_reason, .. } => {
                    assert_eq!(stop_reason, TurnStopReason::Completed);
                    finished_count += 1;
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(finished_count, 1);
        assert_eq!(collected_text, "first answersecond answer");

        {
            let recorded = seen_messages.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            let step2_msgs = &recorded[1];
            assert_eq!(step2_msgs.len(), 3);
            assert_eq!(step2_msgs[0].role, ChatRole::User);
            assert_eq!(step2_msgs[0].content, "initial question");
            assert_eq!(step2_msgs[1].role, ChatRole::Assistant);
            assert_eq!(step2_msgs[1].content, "first answer");
            assert_eq!(step2_msgs[2].role, ChatRole::User);
            assert_eq!(step2_msgs[2].content, "follow-up steer");
        }

        // ターン終了後の steer_turn は InvalidState
        let post_err = live
            .steer_turn(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "turn_stream_1".to_owned(),
                prompt: "too late".to_owned(),
                permission_mode: PermissionMode::default(),
                attachments: Vec::new(),
            })
            .await
            .expect_err("steer after turn must fail");
        assert!(matches!(post_err, DriverError::InvalidState(_)));

        live.shutdown().await.expect("shutdown");
    }

    #[test]
    fn steer_inbox終了直前判定が非空ドレインと空閉鎖を排他的に実行する() {
        let inbox: SharedSteerInbox = Arc::new(StdMutex::new(SteerInboxState::default()));
        {
            let mut guard = inbox.lock().unwrap();
            guard.queue.push_back(DriverTurnInput {
                reasoning_effort: None,
                turn_id: "t1".to_owned(),
                prompt: "pending".to_owned(),
                permission_mode: PermissionMode::default(),
                attachments: Vec::new(),
            });
        }

        // 非空ならドレインして closed = false を維持
        let drained = {
            let mut guard = inbox.lock().unwrap();
            if guard.queue.is_empty() {
                guard.closed = true;
                None
            } else {
                Some(guard.queue.drain(..).collect::<Vec<_>>())
            }
        };
        assert_eq!(drained.as_ref().map(Vec::len), Some(1));
        assert!(!inbox.lock().unwrap().closed);

        // 空なら同一ロック内で closed = true に遷移
        let empty = {
            let mut guard = inbox.lock().unwrap();
            if guard.queue.is_empty() {
                guard.closed = true;
                None
            } else {
                Some(guard.queue.drain(..).collect::<Vec<_>>())
            }
        };
        assert!(empty.is_none());
        assert!(inbox.lock().unwrap().closed);
    }
}
