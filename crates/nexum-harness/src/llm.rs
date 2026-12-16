//! 軸 6: `genai` 多プロバイダ SSE 通信・`SecretStore` 専用認証・モデルルーティング・コスト計算。
//!
//! 認証二層分離規約に従い、`genai` 既定の環境変数フォールバック（`OPENAI_API_KEY` 等）を
//! カスタム `ServiceTargetResolver` により完全に遮断し、`SecretStore` からのみ API キーを解決する。

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use futures_util::{Stream, StreamExt};
use genai::adapter::AdapterKind;
use genai::chat::{
    ChatMessage as GenaiChatMessage, ChatOptions as GenaiChatOptions,
    ChatRequest as GenaiChatRequest, ChatStreamEvent, ContentPart, MessageContent,
    ReasoningEffort as GenaiReasoningEffort, Tool as GenaiTool, ToolCall as GenaiToolCall,
    ToolResponse as GenaiToolResponse,
};
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::{Client, ModelIden, ServiceTarget};
use nexum_contracts::{
    ModelRouteSpec, ModelsAxisConfig, ProviderAdapterKind, ProviderAuthScheme,
    ProviderPresetDescriptor, ReasoningEffort,
};
use nexum_core::secrets::{SecretStore, SecretString};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::ports::{
    ChatMessage, ChatRole, HarnessError, LlmChatRequest, LlmDetailedStreamDelta, LlmStreamDelta,
    LlmTokenUsage, SummaryGenerator, ToolCallRequest, ToolDefinition,
};

/// LLM ストリーミング差分ストリーム型。
pub type LlmDeltaStream = Pin<Box<dyn Stream<Item = Result<LlmStreamDelta, HarnessError>> + Send>>;

/// キャッシュトークン内訳付きの拡張 LLM ストリーミング差分ストリーム型。
pub type LlmDetailedDeltaStream =
    Pin<Box<dyn Stream<Item = Result<LlmDetailedStreamDelta, HarnessError>> + Send>>;

/// 多プロバイダ LLM 通信ポート（`Send + Sync`）。
#[async_trait]
pub trait LlmTransport: Send + Sync {
    /// チャットリクエストを送信し、正規化済み `LlmStreamDelta` ストリームを返す。
    async fn stream_chat(&self, request: LlmChatRequest) -> Result<LlmDeltaStream, HarnessError>;

    /// キャッシュトークン内訳を含む詳細ストリームを返す（既定実装は `stream_chat` をラップ）。
    async fn stream_chat_detailed(
        &self,
        request: LlmChatRequest,
    ) -> Result<LlmDetailedDeltaStream, HarnessError> {
        let base = self.stream_chat(request).await?;
        Ok(Box::pin(
            base.map(|item| item.map(LlmDetailedStreamDelta::Base)),
        ))
    }
}

/// セッション役割およびモデル上書き指定から実行モデルルートを決定する。
///
/// 優先順: `model_override` > `models.roles.<role>` > `models.primary`。
/// `model_override` が `<provider_id>::<model_id>` 形式の場合はプロバイダも上書きし、
/// それ以外の場合は解決済みルートの `provider_id` を維持して `model_id` のみ上書きする。
pub fn resolve_model_route(
    models: &ModelsAxisConfig,
    role: Option<&str>,
    model_override: Option<&str>,
) -> ModelRouteSpec {
    let mut route = role
        .and_then(|r| models.roles.get(r))
        .cloned()
        .unwrap_or_else(|| models.primary.clone());

    if let Some(raw_override) = model_override.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((provider_id, model_id)) = raw_override.split_once("::") {
            let provider_id = provider_id.trim();
            let model_id = model_id.trim();
            if !provider_id.is_empty() && !model_id.is_empty() {
                if route.provider_id != provider_id {
                    route.endpoint = None;
                }
                route.provider_id = provider_id.to_owned();
                route.model_id = model_id.to_owned();
                return route;
            }
        }
        route.model_id = raw_override.to_owned();
    }

    route
}

/// コンパクション要約用のモデルルートを決定する（未指定時は `primary` へフォールバック）。
pub fn resolve_compactor_route(models: &ModelsAxisConfig) -> ModelRouteSpec {
    models
        .compactor
        .clone()
        .unwrap_or_else(|| models.primary.clone())
}

fn sanitize_non_negative_f64(value: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        0.0
    }
}

/// プロバイダ単価表から推定コスト（USD）を算出する。
///
/// 対象プロバイダまたはモデルが単価表に未登録の場合は `0.0` を返す。
pub fn calculate_cost_usd(
    providers: &[ProviderPresetDescriptor],
    provider_id: &str,
    model_id: &str,
    usage: &LlmTokenUsage,
) -> f64 {
    let Some(provider) = providers.iter().find(|p| p.provider_id == provider_id) else {
        return 0.0;
    };
    let Some(model) = provider.models.iter().find(|m| m.model_id == model_id) else {
        return 0.0;
    };

    let input_rate = sanitize_non_negative_f64(model.input_cost_per_million_usd.unwrap_or(0.0));
    let output_rate = sanitize_non_negative_f64(model.output_cost_per_million_usd.unwrap_or(0.0));

    let total = (usage.input_tokens as f64 / 1_000_000.0) * input_rate
        + (usage.output_tokens as f64 / 1_000_000.0) * output_rate;
    sanitize_non_negative_f64(total)
}

/// エンドポイント URL のホストがループバック（`127.0.0.1` / `localhost` / `::1`）であるか判定する。
pub fn is_loopback_endpoint(endpoint: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(endpoint) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed
        .parse::<IpAddr>()
        .is_ok_and(|addr| addr.is_loopback())
}

fn map_adapter_kind(kind: ProviderAdapterKind) -> AdapterKind {
    match kind {
        ProviderAdapterKind::OpenAi | ProviderAdapterKind::OpenAiCompatible => AdapterKind::OpenAI,
        ProviderAdapterKind::Anthropic => AdapterKind::Anthropic,
        ProviderAdapterKind::Gemini => AdapterKind::Gemini,
        ProviderAdapterKind::OpenRouter => AdapterKind::OpenRouter,
        ProviderAdapterKind::Ollama => AdapterKind::Ollama,
        ProviderAdapterKind::Bedrock => AdapterKind::BedrockApi,
        ProviderAdapterKind::Vertex => AdapterKind::Vertex,
    }
}

fn map_reasoning_effort(effort: ReasoningEffort) -> GenaiReasoningEffort {
    match effort {
        ReasoningEffort::Low => GenaiReasoningEffort::Low,
        ReasoningEffort::Medium => GenaiReasoningEffort::Medium,
        ReasoningEffort::High => GenaiReasoningEffort::High,
    }
}

/// `Url::join` が末尾パスセグメント（例: `/v1`）を落とさないよう末尾スラッシュを正規化する。
fn normalize_endpoint_url(raw: &str) -> Result<String, HarnessError> {
    let mut parsed = reqwest::Url::parse(raw).map_err(|err| {
        HarnessError::InvalidConfig(format!("invalid provider endpoint URL: {err}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(HarnessError::InvalidConfig(format!(
            "unsupported provider endpoint scheme '{}': only http and https are allowed",
            parsed.scheme()
        )));
    }
    if !parsed.path().ends_with('/') {
        let with_slash = format!("{}/", parsed.path());
        parsed.set_path(&with_slash);
    }
    Ok(parsed.to_string())
}

fn sanitize_llm_error(message: String, active_secret: Option<&SecretString>) -> String {
    let Some(secret) = active_secret else {
        return message;
    };
    let raw = secret.expose_secret();
    if raw.is_empty() {
        return message;
    }
    message.replace(raw, "[REDACTED]")
}

fn build_genai_messages(messages: &[ChatMessage]) -> Vec<GenaiChatMessage> {
    let mut out = Vec::with_capacity(messages.len());
    for msg in messages {
        match msg.role {
            ChatRole::System => {
                out.push(GenaiChatMessage::system(msg.content.clone()));
            }
            ChatRole::User => {
                out.push(GenaiChatMessage::user(msg.content.clone()));
            }
            ChatRole::Assistant => {
                if msg.tool_calls.is_empty() {
                    out.push(GenaiChatMessage::assistant(msg.content.clone()));
                } else {
                    let mut parts: Vec<ContentPart> = Vec::new();
                    if !msg.content.is_empty() {
                        parts.push(ContentPart::Text(msg.content.clone()));
                    }
                    for call in &msg.tool_calls {
                        let parsed_args = serde_json::from_str::<Value>(&call.arguments_json)
                            .unwrap_or_else(|_| Value::String(call.arguments_json.clone()));
                        parts.push(ContentPart::ToolCall(GenaiToolCall {
                            call_id: call.call_id.clone(),
                            fn_name: call.tool_name.clone(),
                            fn_arguments: parsed_args,
                            thought_signatures: None,
                        }));
                    }
                    out.push(GenaiChatMessage::assistant(MessageContent::from_parts(
                        parts,
                    )));
                }
            }
            ChatRole::Tool => {
                let call_id = msg.tool_call_id.clone().unwrap_or_default();
                let mut response = GenaiToolResponse::new(call_id, msg.content.clone());
                if let Some(name) = msg.name.as_deref() {
                    response = response.with_fn_name(name);
                }
                out.push(GenaiChatMessage::from(response));
            }
        }
    }
    out
}

fn build_genai_tools(tools: &[ToolDefinition]) -> Vec<GenaiTool> {
    tools
        .iter()
        .map(|tool| {
            GenaiTool::new(tool.name.clone())
                .with_description(tool.description.clone())
                .with_schema(tool.input_schema.clone())
        })
        .collect()
}

fn serialize_tool_arguments(value: &Value) -> String {
    match value {
        Value::String(s) => {
            if serde_json::from_str::<Value>(s).is_ok() {
                s.clone()
            } else {
                serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned())
            }
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_owned()),
    }
}

struct ResolvedTarget {
    adapter_kind: AdapterKind,
    model_iden: ModelIden,
    endpoint: Option<Endpoint>,
    auth: AuthData,
    is_loopback: bool,
    active_secret: Option<SecretString>,
}

/// `genai` ベースの既定 `LlmTransport` 実装。
///
/// すべての API キー解決を `Arc<dyn SecretStore>` に強制し、
/// プロセス環境変数への暗黙フォールバックを一切行わない。
pub struct GenaiTransport {
    providers: Vec<ProviderPresetDescriptor>,
    secret_store: Arc<dyn SecretStore>,
    endpoint_overrides: Arc<RwLock<HashMap<String, String>>>,
    disabled_providers: Arc<RwLock<HashSet<String>>>,
}

impl GenaiTransport {
    /// プロバイダ定義一覧と `SecretStore` から `GenaiTransport` を構築する。
    pub fn new(
        providers: Vec<ProviderPresetDescriptor>,
        secret_store: Arc<dyn SecretStore>,
    ) -> Self {
        Self {
            providers,
            secret_store,
            endpoint_overrides: Arc::new(RwLock::new(HashMap::new())),
            disabled_providers: Arc::new(RwLock::new(HashSet::new())),
        }
    }

    /// 共有 `RwLock` による動的エンドポイント上書きマップを接続する。
    pub fn with_shared_endpoint_overrides(
        mut self,
        overrides: Arc<RwLock<HashMap<String, String>>>,
    ) -> Self {
        self.endpoint_overrides = overrides;
        self
    }

    /// 共有 `RwLock` による無効化プロバイダー集合を接続する。
    pub fn with_shared_disabled_providers(
        mut self,
        disabled: Arc<RwLock<HashSet<String>>>,
    ) -> Self {
        self.disabled_providers = disabled;
        self
    }

    /// 特定プロバイダのエンドポイント URL を上書き登録する（テスト・ローカルゲートウェイ用）。
    pub fn with_endpoint_override(
        self,
        provider_id: impl Into<String>,
        endpoint: impl Into<String>,
    ) -> Self {
        if let Ok(mut guard) = self.endpoint_overrides.write() {
            guard.insert(provider_id.into(), endpoint.into());
        }
        self
    }

    /// 特定プロバイダのエンドポイント URL を動的に更新または解除する。
    pub fn set_endpoint_override(&self, provider_id: impl Into<String>, endpoint: Option<String>) {
        if let Ok(mut guard) = self.endpoint_overrides.write() {
            let pid = provider_id.into();
            match endpoint {
                Some(ep) => {
                    guard.insert(pid, ep);
                }
                None => {
                    guard.remove(&pid);
                }
            }
        }
    }

    /// 特定プロバイダの無効化フラグを動的に更新する。
    pub fn set_provider_disabled(&self, provider_id: &str, disabled: bool) {
        if let Ok(mut guard) = self.disabled_providers.write() {
            if disabled {
                guard.insert(provider_id.to_owned());
            } else {
                guard.remove(provider_id);
            }
        }
    }

    /// 保持しているプロバイダ定義一覧を参照する。
    pub fn providers(&self) -> &[ProviderPresetDescriptor] {
        &self.providers
    }

    fn resolve_provider(
        &self,
        provider_id: &str,
    ) -> Result<&ProviderPresetDescriptor, HarnessError> {
        self.providers
            .iter()
            .find(|p| p.provider_id == provider_id)
            .ok_or_else(|| {
                HarnessError::InvalidConfig(format!("unknown provider_id: {provider_id}"))
            })
    }

    fn resolve_target(&self, route: &ModelRouteSpec) -> Result<ResolvedTarget, HarnessError> {
        if self
            .disabled_providers
            .read()
            .is_ok_and(|guard| guard.contains(&route.provider_id))
        {
            return Err(HarnessError::InvalidConfig(format!(
                "provider '{}' is disabled by provider connection settings",
                route.provider_id
            )));
        }

        let provider = self.resolve_provider(&route.provider_id)?;
        let adapter_kind = map_adapter_kind(provider.adapter_kind);

        let override_endpoint = self
            .endpoint_overrides
            .read()
            .ok()
            .and_then(|guard| guard.get(&provider.provider_id).cloned());

        let effective_endpoint_raw = route
            .endpoint
            .as_deref()
            .or(override_endpoint.as_deref())
            .or(provider.default_endpoint.as_deref());

        let is_loopback = effective_endpoint_raw.is_some_and(is_loopback_endpoint);

        let (auth, active_secret) = match provider.auth_scheme {
            ProviderAuthScheme::KeyringApiKey | ProviderAuthScheme::CloudIam => {
                let secret_opt = self.secret_store.get_provider_key(&provider.provider_id)?;
                match secret_opt {
                    Some(secret) if !secret.is_empty() => {
                        let auth = AuthData::from_single(secret.expose_secret().to_owned());
                        (auth, Some(secret))
                    }
                    _ => {
                        return Err(HarnessError::SecretNotConfigured(
                            provider.provider_id.clone(),
                        ));
                    }
                }
            }
            ProviderAuthScheme::NoneLocalOnly => {
                let Some(endpoint_str) = effective_endpoint_raw else {
                    return Err(HarnessError::AuthBoundaryViolation(format!(
                        "provider '{}' uses none_local_only without an explicit loopback endpoint",
                        provider.provider_id
                    )));
                };
                if !is_loopback_endpoint(endpoint_str) {
                    return Err(HarnessError::AuthBoundaryViolation(format!(
                        "provider '{}' with none_local_only cannot connect to non-loopback host: {endpoint_str}",
                        provider.provider_id
                    )));
                }
                let auth = if adapter_kind == AdapterKind::Ollama {
                    AuthData::None
                } else {
                    AuthData::from_single("local-no-auth")
                };
                (auth, None)
            }
        };

        let endpoint = match effective_endpoint_raw {
            Some(raw) => Some(Endpoint::from_owned(normalize_endpoint_url(raw)?)),
            None => None,
        };

        let model_iden = ModelIden::new(adapter_kind, route.model_id.clone());
        Ok(ResolvedTarget {
            adapter_kind,
            model_iden,
            endpoint,
            auth,
            is_loopback,
            active_secret,
        })
    }

    fn build_client(
        &self,
        adapter_kind: AdapterKind,
        model_iden: ModelIden,
        endpoint: Option<Endpoint>,
        auth: AuthData,
        is_loopback: bool,
        active_secret: Option<&SecretString>,
    ) -> Result<Client, HarnessError> {
        let resolver = ServiceTargetResolver::from_resolver_fn(move |orig: ServiceTarget| {
            Ok(ServiceTarget {
                endpoint: endpoint.clone().unwrap_or(orig.endpoint),
                auth: auth.clone(),
                model: model_iden.clone(),
            })
        });

        let mut builder = Client::builder()
            .with_adapter_kind(adapter_kind)
            .with_service_target_resolver(resolver);

        if is_loopback {
            let reqwest_client = reqwest::Client::builder()
                .no_proxy()
                .build()
                .map_err(|err| {
                    HarnessError::LlmError(sanitize_llm_error(
                        format!("failed to build loopback HTTP client: {err}"),
                        active_secret,
                    ))
                })?;
            builder = builder.with_reqwest(reqwest_client);
        }

        builder.build().map_err(|err| {
            HarnessError::LlmError(sanitize_llm_error(
                format!("failed to build genai client: {err}"),
                active_secret,
            ))
        })
    }
}

#[async_trait]
impl LlmTransport for GenaiTransport {
    async fn stream_chat(&self, request: LlmChatRequest) -> Result<LlmDeltaStream, HarnessError> {
        let detailed = self.stream_chat_detailed(request).await?;
        let mapped = detailed.map(|item| {
            item.map(|delta| match delta {
                LlmDetailedStreamDelta::Base(base) => base,
                LlmDetailedStreamDelta::UsageDetailed { usage, .. } => {
                    LlmStreamDelta::Usage { usage }
                }
            })
        });
        Ok(Box::pin(mapped))
    }

    async fn stream_chat_detailed(
        &self,
        request: LlmChatRequest,
    ) -> Result<LlmDetailedDeltaStream, HarnessError> {
        let target = self.resolve_target(&request.route)?;

        let client = self.build_client(
            target.adapter_kind,
            target.model_iden.clone(),
            target.endpoint,
            target.auth,
            target.is_loopback,
            target.active_secret.as_ref(),
        )?;

        let mut chat_req = GenaiChatRequest::from_messages(build_genai_messages(&request.messages));
        if !request.system_prompt.is_empty() {
            chat_req = chat_req.with_system(request.system_prompt.clone());
        }
        if !request.tools.is_empty() {
            chat_req = chat_req.with_tools(build_genai_tools(&request.tools));
        }

        let mut options = GenaiChatOptions::default()
            .with_capture_usage(true)
            .with_capture_tool_calls(true);
        if let Some(temperature) = request.temperature.or(request.route.temperature) {
            options = options.with_temperature(temperature);
        }
        if let Some(max_tokens) = request
            .max_output_tokens
            .or(request.route.max_output_tokens)
        {
            options = options.with_max_tokens(max_tokens);
        }
        if let Some(effort) = request.route.reasoning_effort {
            options = options.with_reasoning_effort(map_reasoning_effort(effort));
        }

        let active_secret = target.active_secret;
        let stream_res = client
            .exec_chat_stream(target.model_iden, chat_req, Some(&options))
            .await
            .map_err(|err| {
                HarnessError::LlmError(sanitize_llm_error(err.to_string(), active_secret.as_ref()))
            })?;

        let providers = self.providers.clone();
        let provider_id = request.route.provider_id.clone();
        let model_id = request.route.model_id.clone();
        let (tx, rx) = mpsc::unbounded_channel();

        tokio::spawn(async move {
            let mut stream = stream_res.stream;
            let mut emitted_done = false;

            while let Some(item) = stream.next().await {
                match item {
                    Ok(ChatStreamEvent::Start) | Ok(ChatStreamEvent::Heartbeat) => {}
                    Ok(ChatStreamEvent::Chunk(chunk)) => {
                        if !chunk.content.is_empty()
                            && tx
                                .send(Ok(LlmDetailedStreamDelta::Base(
                                    LlmStreamDelta::TextDelta {
                                        delta: chunk.content,
                                    },
                                )))
                                .is_err()
                        {
                            return;
                        }
                    }
                    Ok(ChatStreamEvent::ReasoningChunk(chunk)) => {
                        if !chunk.content.is_empty()
                            && tx
                                .send(Ok(LlmDetailedStreamDelta::Base(
                                    LlmStreamDelta::ThoughtDelta {
                                        delta: chunk.content,
                                    },
                                )))
                                .is_err()
                        {
                            return;
                        }
                    }
                    Ok(ChatStreamEvent::ThoughtSignatureChunk(_)) => {}
                    Ok(ChatStreamEvent::ToolCallChunk(_)) => {
                        // 結合済みツール呼び出しは `ChatStreamEvent::End` の `captured_tool_calls` から正規化送出する。
                    }
                    Ok(ChatStreamEvent::End(stream_end)) => {
                        if let Some(tool_calls) = stream_end.captured_tool_calls() {
                            for call in tool_calls {
                                let req = ToolCallRequest {
                                    call_id: call.call_id.clone(),
                                    tool_name: call.fn_name.clone(),
                                    arguments_json: serialize_tool_arguments(&call.fn_arguments),
                                };
                                if tx
                                    .send(Ok(LlmDetailedStreamDelta::Base(
                                        LlmStreamDelta::ToolCallRequested { call: req },
                                    )))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }

                        if let Some(usage) = stream_end.captured_usage {
                            let input_tokens = usage.prompt_tokens.unwrap_or(0).max(0) as u64;
                            let output_tokens = usage.completion_tokens.unwrap_or(0).max(0) as u64;
                            let cached_input_tokens = usage
                                .prompt_tokens_details
                                .as_ref()
                                .and_then(|d| d.cached_tokens)
                                .map(|v| v.max(0) as u64);
                            let cache_creation_input_tokens = usage
                                .prompt_tokens_details
                                .as_ref()
                                .and_then(|d| d.cache_creation_tokens)
                                .map(|v| v.max(0) as u64);
                            let mut normalized = LlmTokenUsage {
                                input_tokens,
                                output_tokens,
                                estimated_cost_usd: 0.0,
                            };
                            normalized.estimated_cost_usd = calculate_cost_usd(
                                &providers,
                                &provider_id,
                                &model_id,
                                &normalized,
                            );
                            if tx
                                .send(Ok(LlmDetailedStreamDelta::UsageDetailed {
                                    usage: normalized,
                                    cached_input_tokens,
                                    cache_creation_input_tokens,
                                }))
                                .is_err()
                            {
                                return;
                            }
                        }

                        let _ = tx.send(Ok(LlmDetailedStreamDelta::Base(LlmStreamDelta::Done)));
                        emitted_done = true;
                    }
                    Err(err) => {
                        let _ = tx.send(Err(HarnessError::LlmError(sanitize_llm_error(
                            err.to_string(),
                            active_secret.as_ref(),
                        ))));
                        return;
                    }
                }
            }

            if !emitted_done {
                let _ = tx.send(Ok(LlmDetailedStreamDelta::Base(LlmStreamDelta::Done)));
            }
        });

        let delta_stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });

        Ok(Box::pin(delta_stream))
    }
}

/// `LlmTransport` と `compactor` ルートを用いて `structured_summary` 用の要約テキストを生成する実装。
pub struct LlmSummaryGenerator {
    transport: Arc<dyn LlmTransport>,
}

impl LlmSummaryGenerator {
    /// 指定された `LlmTransport` で `LlmSummaryGenerator` を生成する。
    pub fn new(transport: Arc<dyn LlmTransport>) -> Self {
        Self { transport }
    }
}

#[async_trait]
impl SummaryGenerator for LlmSummaryGenerator {
    async fn summarize(
        &self,
        summary_prompt: &str,
        messages: &[ChatMessage],
        route: &ModelRouteSpec,
    ) -> Result<(String, LlmTokenUsage), HarnessError> {
        let mut transcript = String::new();
        for msg in messages {
            let role_label = match msg.role {
                ChatRole::System => "system",
                ChatRole::User => "user",
                ChatRole::Assistant => "assistant",
                ChatRole::Tool => "tool",
            };
            transcript.push_str(&format!("[{role_label}]\n{}\n\n", msg.content));
        }

        let request = LlmChatRequest {
            route: route.clone(),
            system_prompt: summary_prompt.to_owned(),
            messages: vec![ChatMessage {
                role: ChatRole::User,
                content: transcript,
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            }],
            tools: Vec::new(),
            temperature: route.temperature,
            max_output_tokens: route.max_output_tokens,
        };

        let mut stream = self.transport.stream_chat(request).await?;
        let mut summary = String::new();
        let mut total_usage = LlmTokenUsage::default();

        while let Some(delta) = stream.next().await {
            match delta? {
                LlmStreamDelta::TextDelta { delta } => summary.push_str(&delta),
                LlmStreamDelta::Usage { usage } => {
                    total_usage.input_tokens =
                        total_usage.input_tokens.saturating_add(usage.input_tokens);
                    total_usage.output_tokens = total_usage
                        .output_tokens
                        .saturating_add(usage.output_tokens);
                    total_usage.estimated_cost_usd += usage.estimated_cost_usd;
                }
                LlmStreamDelta::ThoughtDelta { .. }
                | LlmStreamDelta::ToolCallRequested { .. }
                | LlmStreamDelta::Done => {}
            }
        }

        Ok((summary, total_usage))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nexum_core::presets::load_builtin_providers;
    use nexum_core::secrets::InMemorySecretStore;

    use super::*;

    #[test]
    fn モデルルーティングがoverrideとroleとprimaryとcompactorを正しく解決する() {
        let mut roles = BTreeMap::new();
        roles.insert(
            "architect".to_owned(),
            ModelRouteSpec {
                provider_id: "anthropic".to_owned(),
                model_id: "claude-sonnet-4-5".to_owned(),
                endpoint: Some("https://anthropic-gateway.example.com/v1".to_owned()),
                reasoning_effort: Some(ReasoningEffort::High),
                temperature: None,
                max_output_tokens: None,
            },
        );
        let models = ModelsAxisConfig {
            primary: ModelRouteSpec {
                provider_id: "openai".to_owned(),
                model_id: "gpt-4.1".to_owned(),
                endpoint: Some("https://openai-gateway.example.com/v1".to_owned()),
                reasoning_effort: Some(ReasoningEffort::Medium),
                temperature: None,
                max_output_tokens: None,
            },
            compactor: Some(ModelRouteSpec {
                provider_id: "openai".to_owned(),
                model_id: "gpt-4.1-mini".to_owned(),
                endpoint: None,
                reasoning_effort: Some(ReasoningEffort::Low),
                temperature: None,
                max_output_tokens: None,
            }),
            roles,
        };

        let primary = resolve_model_route(&models, None, None);
        assert_eq!(primary.provider_id, "openai");
        assert_eq!(primary.model_id, "gpt-4.1");
        assert_eq!(
            primary.endpoint.as_deref(),
            Some("https://openai-gateway.example.com/v1")
        );

        let architect = resolve_model_route(&models, Some("architect"), None);
        assert_eq!(architect.provider_id, "anthropic");
        assert_eq!(architect.model_id, "claude-sonnet-4-5");

        let overridden = resolve_model_route(&models, Some("architect"), Some("claude-haiku-4-5"));
        assert_eq!(overridden.provider_id, "anthropic");
        assert_eq!(overridden.model_id, "claude-haiku-4-5");
        assert_eq!(
            overridden.endpoint.as_deref(),
            Some("https://anthropic-gateway.example.com/v1")
        );

        let same_provider_overridden = resolve_model_route(
            &models,
            Some("architect"),
            Some("anthropic::claude-haiku-4-5"),
        );
        assert_eq!(same_provider_overridden.provider_id, "anthropic");
        assert_eq!(
            same_provider_overridden.endpoint.as_deref(),
            Some("https://anthropic-gateway.example.com/v1")
        );

        let provider_overridden =
            resolve_model_route(&models, None, Some("gemini::gemini-2.5-flash"));
        assert_eq!(provider_overridden.provider_id, "gemini");
        assert_eq!(provider_overridden.model_id, "gemini-2.5-flash");
        assert_eq!(provider_overridden.endpoint, None);

        let compactor = resolve_compactor_route(&models);
        assert_eq!(compactor.model_id, "gpt-4.1-mini");
    }

    #[test]
    fn コスト計算が単価表と未登録モデルと非有限負値を正しく扱う() {
        let mut providers = load_builtin_providers();
        let usage = LlmTokenUsage {
            input_tokens: 500_000,
            output_tokens: 250_000,
            estimated_cost_usd: 0.0,
        };
        // openai gpt-4.1: input $2.0/1M, output $8.0/1M -> 0.5*2.0 + 0.25*8.0 = 3.0
        let cost = calculate_cost_usd(&providers, "openai", "gpt-4.1", &usage);
        assert!((cost - 3.0).abs() < 1e-9);

        let unknown_cost = calculate_cost_usd(&providers, "openai", "unknown-model", &usage);
        assert_eq!(unknown_cost, 0.0);

        // NaN / Infinity / 負の単価は 0.0 へサニタイズされる
        {
            let openai = providers
                .iter_mut()
                .find(|p| p.provider_id == "openai")
                .expect("openai preset");
            let gpt = openai
                .models
                .iter_mut()
                .find(|m| m.model_id == "gpt-4.1")
                .expect("gpt-4.1 model");
            gpt.input_cost_per_million_usd = Some(f64::NAN);
            gpt.output_cost_per_million_usd = Some(f64::INFINITY);
        }
        assert_eq!(
            calculate_cost_usd(&providers, "openai", "gpt-4.1", &usage),
            0.0
        );

        {
            let openai = providers
                .iter_mut()
                .find(|p| p.provider_id == "openai")
                .expect("openai preset");
            let gpt = openai
                .models
                .iter_mut()
                .find(|m| m.model_id == "gpt-4.1")
                .expect("gpt-4.1 model");
            gpt.input_cost_per_million_usd = Some(-10.0);
            gpt.output_cost_per_million_usd = Some(f64::NEG_INFINITY);
        }
        assert_eq!(
            calculate_cost_usd(&providers, "openai", "gpt-4.1", &usage),
            0.0
        );
    }

    #[test]
    fn ループバック判定とエンドポイント正規化が不正スキームとuserinfoと偽装ホストを拒否する() {
        assert!(is_loopback_endpoint("http://127.0.0.1:11434/v1"));
        assert!(is_loopback_endpoint("https://127.0.0.1:11434/v1"));
        assert!(is_loopback_endpoint("http://localhost:8080/v1"));
        assert!(is_loopback_endpoint("http://[::1]:8080/v1"));
        assert!(!is_loopback_endpoint("https://api.openai.com/v1"));
        assert!(!is_loopback_endpoint("http://192.168.1.10:11434/v1"));
        assert!(!is_loopback_endpoint("not-a-url"));
        assert!(!is_loopback_endpoint("file://localhost/etc/passwd"));
        assert!(!is_loopback_endpoint("http://127.0.0.1.evil.com/"));
        assert!(!is_loopback_endpoint("http://localhost@evil.com/"));
        assert!(!is_loopback_endpoint("http://[::1].evil.com/"));
        assert!(!is_loopback_endpoint("http://user:pass@127.0.0.1:8080/v1"));

        assert!(normalize_endpoint_url("http://127.0.0.1:8080/v1").is_ok());
        assert!(matches!(
            normalize_endpoint_url("file://localhost/etc/passwd"),
            Err(HarnessError::InvalidConfig(_))
        ));
    }

    #[test]
    fn cloud_iamプロバイダもsecret未登録時にsecret_not_configuredを返す() {
        let store = Arc::new(InMemorySecretStore::new());
        let transport = GenaiTransport::new(load_builtin_providers(), store);
        for provider_id in ["bedrock", "vertex"] {
            let route = ModelRouteSpec {
                provider_id: provider_id.to_owned(),
                model_id: "test-model".to_owned(),
                endpoint: None,
                reasoning_effort: None,
                temperature: None,
                max_output_tokens: None,
            };
            let err = transport
                .resolve_target(&route)
                .err()
                .expect("cloud iam without secret must fail");
            assert!(
                matches!(err, HarnessError::SecretNotConfigured(ref p) if p == provider_id),
                "expected SecretNotConfigured for {provider_id}, got {err:?}"
            );
        }
    }

    #[test]
    fn キーリング障害時にsecret_store_unavailableを返す() {
        let store = Arc::new(InMemorySecretStore::new());
        store.set_unavailable(Some("keyring locked".to_owned()));
        let transport = GenaiTransport::new(load_builtin_providers(), store);
        let route = ModelRouteSpec {
            provider_id: "openai".to_owned(),
            model_id: "gpt-4.1".to_owned(),
            endpoint: None,
            reasoning_effort: None,
            temperature: None,
            max_output_tokens: None,
        };
        let err = transport
            .resolve_target(&route)
            .err()
            .expect("unavailable secret store must fail");
        assert!(matches!(err, HarnessError::SecretStoreUnavailable(_)));
    }

    #[test]
    fn 無効化された内蔵プロバイダはresolve_targetで拒否される() {
        let store = Arc::new(InMemorySecretStore::new());
        store
            .set_provider_key("openai", SecretString::from("sk-fixture"))
            .expect("set key");
        let transport = GenaiTransport::new(load_builtin_providers(), store);
        transport.set_provider_disabled("openai", true);
        let route = ModelRouteSpec {
            provider_id: "openai".to_owned(),
            model_id: "gpt-4.1".to_owned(),
            endpoint: None,
            reasoning_effort: None,
            temperature: None,
            max_output_tokens: None,
        };
        let err = transport
            .resolve_target(&route)
            .err()
            .expect("disabled provider must fail");
        assert!(matches!(err, HarnessError::InvalidConfig(ref msg) if msg.contains("disabled")));
    }
}
