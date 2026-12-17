#![forbid(unsafe_code)]
//! プロバイダー接続設定・CLI/認証状態ライブ検出・利用可能モデルカタログサービス。
//!
//! - 外部 CLI（ACP / Claude Code CLI）と内蔵ハーネスプロバイダーを並列・非ブロッキングで検査する。
//! - 読み取り専用・無課金プローブのみを行い、平文トークン・API キー・メールアドレス等の PII を
//!   ログ・RPC レスポンス・キャッシュへ一切含めない。

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use nexum_contracts::{
    AuthLayer, ErrorCode, ProviderAuthScheme, ProviderAuthStatus, ProviderCliUpdateParams,
    ProviderConnectionConfig, ProviderConnectionKind, ProviderConnectionTestResult,
    ProviderConnectionView, ProviderConnectionsListResult, ProviderModelDescriptor,
    ProviderPresetDescriptor,
};
use nexum_core::id::unix_time_ms;
use nexum_core::presets::{ExternalAgentPreset, load_builtin_external_agents};
use nexum_core::secrets::SecretStore;
use nexum_core::security::{
    is_strict_loopback_ip, sanitize_plan_cli_env, validate_provider_endpoint_url,
};
use nexum_drivers::runtime_override::{apply_home_dir_env, current_home_dir};
use nexum_drivers::{expand_tilde_path, find_executable};
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_storage::SqliteStorage;
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use url::{Host, Url};

const CLI_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CLI_PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const OLLAMA_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
const MAX_PROBE_FILE_BYTES: u64 = 64 * 1024;
const MAX_PROBE_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_OLLAMA_RESPONSE_BYTES: usize = 256 * 1024;
const CACHE_TTL_MS: u64 = 30_000;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// ライブ検出結果のキャッシュおよび単体/一括プローブを提供するサービス。
pub struct ProviderConnectionService {
    storage: SqliteStorage,
    secret_store: Arc<dyn SecretStore>,
    external_presets: Vec<ExternalAgentPreset>,
    builtin_providers: Vec<ProviderPresetDescriptor>,
    runtime_endpoint_overrides: HashMap<String, String>,
    cache: RwLock<Option<ProviderConnectionsListResult>>,
    cache_generation: AtomicU64,
}

impl ProviderConnectionService {
    /// 標準プリセット・シークレットストア・SQLite ストアからサービスを構築する。
    pub fn new(
        storage: SqliteStorage,
        secret_store: Arc<dyn SecretStore>,
        builtin_providers: Vec<ProviderPresetDescriptor>,
        runtime_endpoint_overrides: HashMap<String, String>,
    ) -> Self {
        Self {
            storage,
            secret_store,
            external_presets: load_builtin_external_agents(),
            builtin_providers,
            runtime_endpoint_overrides,
            cache: RwLock::new(None),
            cache_generation: AtomicU64::new(0),
        }
    }

    /// 指定 `provider_id` が外部 CLI または内蔵ハーネスプロバイダーとして定義済みか返す。
    pub fn is_known_provider(&self, provider_id: &str) -> bool {
        self.external_presets.iter().any(|p| p.id == provider_id)
            || self
                .builtin_providers
                .iter()
                .any(|p| p.provider_id == provider_id)
    }

    /// 指定 `provider_id` のプロバイダー種別を返す（未登録は `None`）。
    pub fn provider_kind(&self, provider_id: &str) -> Option<ProviderConnectionKind> {
        if self.external_presets.iter().any(|p| p.id == provider_id) {
            return Some(ProviderConnectionKind::PlanCli);
        }
        self.builtin_providers
            .iter()
            .find(|p| p.provider_id == provider_id)
            .map(|p| match p.auth_scheme {
                ProviderAuthScheme::KeyringApiKey => ProviderConnectionKind::ApiKey,
                ProviderAuthScheme::CloudIam => ProviderConnectionKind::CloudIam,
                ProviderAuthScheme::NoneLocalOnly => ProviderConnectionKind::Local,
            })
    }

    /// 指定 `provider_id` が内蔵プロバイダーの場合、その `ProviderAuthScheme` を返す。
    pub fn builtin_auth_scheme(&self, provider_id: &str) -> Option<ProviderAuthScheme> {
        self.builtin_providers
            .iter()
            .find(|p| p.provider_id == provider_id)
            .map(|p| p.auth_scheme)
    }

    /// キャッシュを破棄し、世代カウンタを単調増加させる（設定更新・API キー変更時に呼び出す）。
    pub async fn invalidate_cache(&self) {
        self.cache_generation.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.cache.write().await;
        *guard = None;
    }

    /// 現在のキャッシュ世代値を返す（テスト・検証用）。
    pub fn current_cache_generation(&self) -> u64 {
        self.cache_generation.load(Ordering::Acquire)
    }

    /// 世代一致時のみキャッシュへ一覧結果を書き込む（古い世代のプローブ結果による上書きを防止）。
    async fn store_cache_if_generation_matches(
        &self,
        start_gen: u64,
        result: ProviderConnectionsListResult,
    ) -> bool {
        let mut guard = self.cache.write().await;
        if self.cache_generation.load(Ordering::Acquire) == start_gen {
            *guard = Some(result);
            true
        } else {
            false
        }
    }

    /// 全プロバイダーの接続状態一覧を取得する（有効なキャッシュがあれば再利用）。
    pub async fn list_connections(&self) -> ProviderConnectionsListResult {
        let now = unix_time_ms();
        {
            let guard = self.cache.read().await;
            if let Some(cached) = guard.as_ref()
                && now.saturating_sub(cached.checked_at_ms) < CACHE_TTL_MS
            {
                return cached.clone();
            }
        }
        self.refresh_connections(None).await
    }

    /// 指定（または全件）プロバイダーを再プローブし、最新の一覧を返す。
    pub async fn refresh_connections(
        &self,
        target_provider_id: Option<&str>,
    ) -> ProviderConnectionsListResult {
        if let Some(target_id) = target_provider_id
            && self.is_known_provider(target_id)
        {
            let start_gen = self.cache_generation.load(Ordering::Acquire);
            let has_cache = self.cache.read().await.is_some();
            if has_cache && let Some(updated_view) = self.probe_single_provider(target_id).await {
                let mut guard = self.cache.write().await;
                if self.cache_generation.load(Ordering::Acquire) == start_gen
                    && let Some(cached) = guard.as_mut()
                {
                    if let Some(slot) = cached
                        .providers
                        .iter_mut()
                        .find(|p| p.provider_id == target_id)
                    {
                        *slot = updated_view;
                    } else {
                        cached.providers.push(updated_view);
                    }
                    // 一覧全体の checked_at_ms（TTL 基準）は巻き戻し・延命しない。
                    return cached.clone();
                }
            }
        }

        let start_gen = self.cache_generation.load(Ordering::Acquire);
        let configs = self.load_configs_map().await;
        let checked_at_ms = unix_time_ms();
        let mut join_set: JoinSet<(usize, ProviderConnectionView)> = JoinSet::new();
        let mut index = 0usize;

        for preset in &self.external_presets {
            let idx = index;
            index += 1;
            let preset = preset.clone();
            let config = configs.get(&preset.id).cloned();
            join_set.spawn(async move {
                let view = probe_external_agent(&preset, config.as_ref(), checked_at_ms).await;
                (idx, view)
            });
        }

        for preset in &self.builtin_providers {
            let idx = index;
            index += 1;
            let preset = preset.clone();
            let config = configs.get(&preset.provider_id).cloned();
            let secret_store = Arc::clone(&self.secret_store);
            let runtime_ep = self
                .runtime_endpoint_overrides
                .get(&preset.provider_id)
                .cloned();
            join_set.spawn(async move {
                let view = probe_builtin_provider(
                    &preset,
                    config.as_ref(),
                    secret_store.as_ref(),
                    runtime_ep.as_deref(),
                    checked_at_ms,
                )
                .await;
                (idx, view)
            });
        }

        let mut indexed_results: Vec<(usize, ProviderConnectionView)> =
            Vec::with_capacity(self.external_presets.len() + self.builtin_providers.len());
        while let Some(joined) = join_set.join_next().await {
            if let Ok(item) = joined {
                indexed_results.push(item);
            }
        }
        indexed_results.sort_by_key(|(idx, _)| *idx);
        let providers: Vec<ProviderConnectionView> =
            indexed_results.into_iter().map(|(_, v)| v).collect();

        let result = ProviderConnectionsListResult {
            providers,
            checked_at_ms,
        };
        let _ = self
            .store_cache_if_generation_matches(start_gen, result.clone())
            .await;
        result
    }

    /// 単一プロバイダーを強制的にライブプローブし、結果を返す（未登録 ID は `None`）。
    pub async fn probe_single_provider(&self, provider_id: &str) -> Option<ProviderConnectionView> {
        let checked_at_ms = unix_time_ms();
        let config = self
            .storage
            .get_provider_connection(provider_id)
            .await
            .ok()
            .flatten();

        if let Some(preset) = self.external_presets.iter().find(|p| p.id == provider_id) {
            return Some(probe_external_agent(preset, config.as_ref(), checked_at_ms).await);
        }

        if let Some(preset) = self
            .builtin_providers
            .iter()
            .find(|p| p.provider_id == provider_id)
        {
            let runtime_ep = self
                .runtime_endpoint_overrides
                .get(&preset.provider_id)
                .map(String::as_str);
            return Some(
                probe_builtin_provider(
                    preset,
                    config.as_ref(),
                    self.secret_store.as_ref(),
                    runtime_ep,
                    checked_at_ms,
                )
                .await,
            );
        }

        None
    }

    /// 単一プロバイダーをライブ検査してテスト結果を構築する（世代一致時のみキャッシュ対象エントリを同期更新）。
    pub async fn test_connection(&self, provider_id: &str) -> Option<ProviderConnectionTestResult> {
        let start_gen = self.cache_generation.load(Ordering::Acquire);
        let view = self.probe_single_provider(provider_id).await?;
        {
            let mut guard = self.cache.write().await;
            if self.cache_generation.load(Ordering::Acquire) == start_gen
                && let Some(cached) = guard.as_mut()
                && let Some(slot) = cached
                    .providers
                    .iter_mut()
                    .find(|p| p.provider_id == provider_id)
            {
                *slot = view.clone();
            }
        }
        let ok = view.usable;
        let message = summarize_test_message(&view);
        Some(ProviderConnectionTestResult {
            provider: view,
            ok,
            message,
        })
    }

    async fn load_configs_map(&self) -> HashMap<String, ProviderConnectionConfig> {
        self.storage
            .list_provider_connections()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.provider_id.clone(), c))
            .collect()
    }
}

/// `provider.connections.update_cli` RPC ハンドラ（未有効化スタブ）。
pub(crate) async fn handle_update_cli(
    state: &Arc<crate::AppState>,
    params: ProviderCliUpdateParams,
) -> Result<serde_json::Value, crate::rpc::RpcError> {
    let provider_id = params.provider_id.trim();
    if provider_id.is_empty() {
        return Err(crate::rpc::RpcError::new(
            ErrorCode::InvalidParams,
            "provider_id must not be empty",
        ));
    }
    if !state.provider_connections.is_known_provider(provider_id) {
        return Err(crate::rpc::RpcError::new(
            ErrorCode::NotFound,
            format!("unknown provider_id: {provider_id}"),
        ));
    }
    Err(crate::rpc::RpcError::new(
        ErrorCode::DriverUnavailable,
        "provider CLI update is not enabled yet",
    ))
}

/// リモート（`AuthContext::RemotePasskey` 等）へ返却するビューからホスト固有ローカルパス情報をマスクする。
pub fn redact_view_for_remote(view: &mut ProviderConnectionView) {
    view.resolved_binary_path = None;
    view.binary_path_override = None;
    view.home_dir_override = None;
    view.update_supported = false;
    view.update_command_label = None;

    match &mut view.auth_status {
        ProviderAuthStatus::NotInstalled { expected_command } => {
            if let Some(default_cmd) = view.default_command.as_deref() {
                *expected_command = default_cmd.to_owned();
            } else {
                let basename = Path::new(expected_command.as_str())
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("cli");
                *expected_command = basename.to_owned();
            }
        }
        ProviderAuthStatus::Error { message } if contains_local_path_hint(message) => {
            *message = "プロバイダー接続エラーが発生しました".to_owned();
        }
        _ => {}
    }
}

/// リモートクライアント向けに一覧結果全体のローカルパス情報をマスクする。
pub fn redact_list_result_for_remote(result: &mut ProviderConnectionsListResult) {
    for view in &mut result.providers {
        redact_view_for_remote(view);
    }
}

fn contains_local_path_hint(message: &str) -> bool {
    message.contains(":\\")
        || message.contains("/Users/")
        || message.contains("/home/")
        || message.contains("/usr/")
        || message.contains("/opt/")
        || message.contains("/var/")
        || message.contains("/etc/")
        || message.contains("\\\\")
}

fn summarize_test_message(view: &ProviderConnectionView) -> String {
    if view.usable {
        let model_count = view.available_models.len();
        return match &view.auth_status {
            ProviderAuthStatus::Authenticated {
                plan_label: Some(plan),
                ..
            } => format!(
                "{} に接続可能です（{plan} / 利用可能モデル {model_count} 件）",
                view.display_name
            ),
            _ => format!(
                "{} に接続可能です（利用可能モデル {model_count} 件）",
                view.display_name
            ),
        };
    }

    match &view.auth_status {
        ProviderAuthStatus::Disabled => format!("{} は無効化されています", view.display_name),
        ProviderAuthStatus::NotInstalled { expected_command } => {
            format!("コマンド '{expected_command}' が見つかりません")
        }
        ProviderAuthStatus::Unauthenticated { hint } => {
            format!("未認証です: {hint}")
        }
        ProviderAuthStatus::Error { message } => format!("接続エラー: {message}"),
        ProviderAuthStatus::Authenticated { .. } => {
            format!("{} は現在利用できません", view.display_name)
        }
    }
}

async fn probe_external_agent(
    preset: &ExternalAgentPreset,
    config: Option<&ProviderConnectionConfig>,
    checked_at_ms: u64,
) -> ProviderConnectionView {
    let enabled = config.is_none_or(|c| c.enabled);
    let usage_access_enabled = config.is_none_or(|c| c.usage_access_enabled);
    let display_name = config
        .and_then(|c| c.display_name.clone())
        .unwrap_or_else(|| preset.display_name.clone());
    let binary_path_override = config.and_then(|c| c.binary_path.clone());
    let home_dir_override = config.and_then(|c| c.home_dir.clone());

    let effective_command = binary_path_override
        .as_deref()
        .map(|raw| expand_tilde_path(raw).to_string_lossy().into_owned())
        .unwrap_or_else(|| preset.command.clone());

    let primary_cmd_for_blocking = effective_command.clone();
    let fallback_cmd_for_blocking = preset.version_fallback_command.clone();
    let (resolved_primary, resolved_fallback) = tokio::task::spawn_blocking(move || {
        let primary = find_executable(&primary_cmd_for_blocking);
        let fallback = if primary.is_none() {
            fallback_cmd_for_blocking
                .as_deref()
                .and_then(find_executable)
        } else {
            None
        };
        (primary, fallback)
    })
    .await
    .unwrap_or((None, None));

    let installed = resolved_primary.is_some();
    let resolved_binary_path = resolved_primary
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());

    let version_probe_cmd = resolved_primary
        .as_ref()
        .or(resolved_fallback.as_ref())
        .map(|p| p.to_string_lossy().into_owned());

    let detected_version = if enabled && let Some(bin) = version_probe_cmd.as_deref() {
        probe_cli_version(
            bin,
            preset.home_dir_env.as_deref(),
            home_dir_override.as_deref(),
        )
        .await
    } else {
        None
    };

    let auth_status = if !enabled {
        ProviderAuthStatus::Disabled
    } else if !installed {
        let expected_command = if resolved_fallback.is_some()
            && let Some(fallback) = preset.version_fallback_command.as_deref()
        {
            format!(
                "{effective_command} ({fallback} CLI は検出済みです。{effective_command} を導入するかカスタムバイナリパスを指定してください)"
            )
        } else {
            effective_command.clone()
        };
        ProviderAuthStatus::NotInstalled { expected_command }
    } else {
        probe_external_cli_auth(
            preset,
            resolved_binary_path.as_deref(),
            home_dir_override.as_deref(),
        )
        .await
    };

    let usable =
        enabled && installed && matches!(auth_status, ProviderAuthStatus::Authenticated { .. });

    let available_models = if usable {
        preset
            .models
            .iter()
            .map(|m| ProviderModelDescriptor {
                model_id: m.model_id.clone(),
                display_name: m.display_name.clone(),
                provider_id: preset.id.clone(),
                driver_id: preset.id.clone(),
                supports_reasoning: m.supports_reasoning,
                context_window_tokens: m.context_window_tokens,
                is_default: m.is_default,
                source: "driver_catalog".to_owned(),
            })
            .collect()
    } else {
        Vec::new()
    };

    ProviderConnectionView {
        provider_id: preset.id.clone(),
        driver_id: preset.id.clone(),
        kind: ProviderConnectionKind::PlanCli,
        auth_layer: preset.auth_layer,
        default_display_name: preset.display_name.clone(),
        display_name,
        enabled,
        usable,
        installed,
        detected_version,
        latest_version: None,
        update_available: None,
        update_supported: false,
        update_command_label: None,
        models_source: None,
        resolved_binary_path,
        default_command: Some(preset.command.clone()),
        binary_path_override,
        home_dir_env_name: preset.home_dir_env.clone(),
        home_dir_override,
        default_home_dir: preset.default_home_dir.clone(),
        usage_access_enabled,
        has_api_key: false,
        default_endpoint: None,
        endpoint_override: None,
        auth_status,
        login_command_hint: preset.login_hint.clone(),
        available_models,
        checked_at_ms,
    }
}

async fn probe_builtin_provider(
    preset: &ProviderPresetDescriptor,
    config: Option<&ProviderConnectionConfig>,
    secret_store: &dyn SecretStore,
    runtime_endpoint_override: Option<&str>,
    checked_at_ms: u64,
) -> ProviderConnectionView {
    let enabled = config.is_none_or(|c| c.enabled);
    let usage_access_enabled = config.is_none_or(|c| c.usage_access_enabled);
    let display_name = config
        .and_then(|c| c.display_name.clone())
        .unwrap_or_else(|| preset.display_name.clone());
    let endpoint_override = config.and_then(|c| c.endpoint_override.clone());
    let effective_endpoint = endpoint_override
        .as_deref()
        .or(runtime_endpoint_override)
        .or(preset.default_endpoint.as_deref());

    let kind = match preset.auth_scheme {
        ProviderAuthScheme::KeyringApiKey => ProviderConnectionKind::ApiKey,
        ProviderAuthScheme::CloudIam => ProviderConnectionKind::CloudIam,
        ProviderAuthScheme::NoneLocalOnly => ProviderConnectionKind::Local,
    };

    let has_api_key = matches!(
        preset.auth_scheme,
        ProviderAuthScheme::KeyringApiKey | ProviderAuthScheme::CloudIam
    ) && secret_store
        .get_provider_key(&preset.provider_id)
        .ok()
        .flatten()
        .is_some_and(|s| !s.is_empty());

    let (installed, auth_status, live_models): (
        bool,
        ProviderAuthStatus,
        Option<Vec<ProviderModelDescriptor>>,
    ) = if !enabled {
        (true, ProviderAuthStatus::Disabled, None)
    } else {
        match preset.auth_scheme {
            ProviderAuthScheme::KeyringApiKey => {
                let status = if has_api_key {
                    ProviderAuthStatus::Authenticated {
                        plan_label: Some("API Key".to_owned()),
                        detail: None,
                    }
                } else {
                    ProviderAuthStatus::Unauthenticated {
                        hint: "OS キーリングに API キーを登録してください".to_owned(),
                    }
                };
                (true, status, None)
            }
            ProviderAuthScheme::NoneLocalOnly => {
                // Ollama 等のローカルサーバーに対して /api/tags をライブ照会する
                match probe_ollama_models(effective_endpoint, &preset.provider_id).await {
                    Ok(models) => {
                        let detail = Some(format!("{} models detected", models.len()));
                        (
                            true,
                            ProviderAuthStatus::Authenticated {
                                plan_label: Some("Local".to_owned()),
                                detail,
                            },
                            Some(models),
                        )
                    }
                    Err(message) => (false, ProviderAuthStatus::Error { message }, None),
                }
            }
            ProviderAuthScheme::CloudIam => {
                // GenaiTransport の現行実行要件（has_provider_key 必須）と整合させ、
                // キー未設定時に usable=true とならないよう Unauthenticated を返す。
                if !has_api_key {
                    (
                        true,
                        ProviderAuthStatus::Unauthenticated {
                            hint: "OS キーリングにクラウド認証キーを登録してください".to_owned(),
                        },
                        None,
                    )
                } else {
                    let pid = preset.provider_id.clone();
                    let iam_status =
                        tokio::task::spawn_blocking(move || probe_cloud_iam_auth(&pid))
                            .await
                            .unwrap_or_else(|_| ProviderAuthStatus::Authenticated {
                                plan_label: Some("Cloud Key".to_owned()),
                                detail: None,
                            });
                    let status = match iam_status {
                        ProviderAuthStatus::Authenticated { .. } => iam_status,
                        _ => ProviderAuthStatus::Authenticated {
                            plan_label: Some("Cloud Key".to_owned()),
                            detail: None,
                        },
                    };
                    (true, status, None)
                }
            }
        }
    };

    let usable =
        enabled && installed && matches!(auth_status, ProviderAuthStatus::Authenticated { .. });

    let available_models = if usable {
        if let Some(models) = live_models {
            models
        } else {
            preset
                .models
                .iter()
                .enumerate()
                .map(|(idx, m)| ProviderModelDescriptor {
                    model_id: m.model_id.clone(),
                    display_name: m.display_name.clone(),
                    provider_id: preset.provider_id.clone(),
                    driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
                    supports_reasoning: m.supports_reasoning,
                    context_window_tokens: u32::try_from(m.context_window_tokens).ok(),
                    is_default: idx == 0,
                    source: "preset".to_owned(),
                })
                .collect()
        }
    } else {
        Vec::new()
    };

    ProviderConnectionView {
        provider_id: preset.provider_id.clone(),
        driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
        kind,
        auth_layer: AuthLayer::ApiKeyOrIam,
        default_display_name: preset.display_name.clone(),
        display_name,
        enabled,
        usable,
        installed,
        detected_version: None,
        latest_version: None,
        update_available: None,
        update_supported: false,
        update_command_label: None,
        models_source: None,
        resolved_binary_path: None,
        default_command: None,
        binary_path_override: None,
        home_dir_env_name: None,
        home_dir_override: None,
        default_home_dir: None,
        usage_access_enabled,
        has_api_key,
        default_endpoint: preset.default_endpoint.clone(),
        endpoint_override,
        auth_status,
        login_command_hint: None,
        available_models,
        checked_at_ms,
    }
}

// -----------------------------------------------------------------------------
// 外部 CLI バイナリ解決・バージョン抽出・認証プローブ（非 PII・読み取り専用）
// -----------------------------------------------------------------------------

async fn run_cli_probe(
    binary: &str,
    args: &[&str],
    home_dir_env: Option<&str>,
    home_dir_override: Option<&str>,
) -> Option<(bool, String)> {
    let mut cmd = Command::new(binary);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    sanitize_plan_cli_env(&mut cmd);
    if apply_home_dir_env(&mut cmd, home_dir_env, home_dir_override).is_err() {
        return None;
    }

    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let mut out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(s) = stdout {
            let _ = s
                .take(MAX_PROBE_OUTPUT_BYTES as u64)
                .read_to_end(&mut buf)
                .await;
        }
        buf
    });
    let mut err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(s) = stderr {
            let _ = s
                .take(MAX_PROBE_OUTPUT_BYTES as u64)
                .read_to_end(&mut buf)
                .await;
        }
        buf
    });

    let status = match tokio::time::timeout(CLI_PROBE_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => status,
        _ => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return None;
        }
    };

    let stdout_bytes = match tokio::time::timeout(CLI_PIPE_DRAIN_TIMEOUT, &mut out_task).await {
        Ok(Ok(bytes)) => bytes,
        _ => {
            out_task.abort();
            Vec::new()
        }
    };
    let stderr_bytes = match tokio::time::timeout(CLI_PIPE_DRAIN_TIMEOUT, &mut err_task).await {
        Ok(Ok(bytes)) => bytes,
        _ => {
            err_task.abort();
            Vec::new()
        }
    };
    let mut combined = String::from_utf8_lossy(&stdout_bytes).into_owned();
    if !stderr_bytes.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&stderr_bytes));
    }
    Some((status.success(), combined))
}

async fn probe_cli_version(
    binary: &str,
    home_dir_env: Option<&str>,
    home_dir_override: Option<&str>,
) -> Option<String> {
    let (_, output) =
        run_cli_probe(binary, &["--version"], home_dir_env, home_dir_override).await?;
    extract_semver(&output)
}

/// 出力テキストから最初の semver（例: `v0.174.0`）を抽出する。
pub(crate) fn extract_semver(text: &str) -> Option<String> {
    for token in text.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\'')
    }) {
        let stripped = token.strip_prefix('v').unwrap_or(token);
        let core = stripped.split(['-', '+']).next().unwrap_or("");
        let mut parts = core.split('.');
        let (Some(maj), Some(min), Some(pat), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if !maj.is_empty()
            && !min.is_empty()
            && !pat.is_empty()
            && maj.bytes().all(|b| b.is_ascii_digit())
            && min.bytes().all(|b| b.is_ascii_digit())
            && pat.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("v{core}"));
        }
    }
    None
}

fn resolve_agent_home_dir(
    home_dir_override: Option<&str>,
    home_dir_env: Option<&str>,
    default_home_dir: Option<&str>,
) -> Option<PathBuf> {
    if let Some(raw) = home_dir_override
        && !raw.trim().is_empty()
    {
        return Some(expand_tilde_path(raw));
    }
    if let Some(env_name) = home_dir_env
        && let Ok(val) = std::env::var(env_name)
        && !val.trim().is_empty()
    {
        return Some(expand_tilde_path(&val));
    }
    default_home_dir.map(expand_tilde_path)
}

fn read_bounded_json(path: &Path) -> Option<Value> {
    // 通常ファイルのみ許可し、Unix FIFO / 名前付きパイプの open による永久ブロックを防止する。
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_PROBE_FILE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn non_empty_json_string(val: Option<&Value>) -> bool {
    val.and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// JWT ペイロードから非 PII の `chatgpt_plan_type` のみを安全に抽出する。
///
/// `email` / `sub` / `name` やトークン原文は一切読み取らず・返却しない。
pub(crate) fn extract_codex_plan_label_from_jwt(jwt: &str) -> Option<String> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| URL_SAFE.decode(payload_b64))
        .ok()?;
    if payload_bytes.len() > MAX_PROBE_FILE_BYTES as usize {
        return None;
    }
    let payload: Value = serde_json::from_slice(&payload_bytes).ok()?;

    let raw_plan = payload
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_plan_type"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("chatgpt_plan_type").and_then(Value::as_str))?;

    normalize_codex_plan_label(raw_plan)
}

fn normalize_codex_plan_label(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "plus" => Some("ChatGPT Plus".to_owned()),
        "pro" => Some("ChatGPT Pro".to_owned()),
        "team" => Some("ChatGPT Team".to_owned()),
        "enterprise" => Some("ChatGPT Enterprise".to_owned()),
        "free" => Some("ChatGPT Free".to_owned()),
        "edu" => Some("ChatGPT Edu".to_owned()),
        other
            if other
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') =>
        {
            Some(format!("ChatGPT {other}"))
        }
        _ => None,
    }
}

fn sanitize_plan_label(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 32
        || trimmed.contains('@')
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
    {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

pub(crate) fn probe_codex_auth_in_dir(home_dir: &Path, login_hint: &str) -> ProviderAuthStatus {
    let auth_path = home_dir.join("auth.json");
    let Some(json) = read_bounded_json(&auth_path) else {
        return ProviderAuthStatus::Unauthenticated {
            hint: login_hint.to_owned(),
        };
    };

    let tokens = json.get("tokens");
    let has_access = non_empty_json_string(tokens.and_then(|t| t.get("access_token")));
    let has_id = non_empty_json_string(tokens.and_then(|t| t.get("id_token")));
    let has_api_key = non_empty_json_string(json.get("OPENAI_API_KEY"));

    if !(has_access || has_id || has_api_key) {
        return ProviderAuthStatus::Unauthenticated {
            hint: login_hint.to_owned(),
        };
    }

    let plan_label = tokens
        .and_then(|t| t.get("id_token"))
        .and_then(Value::as_str)
        .and_then(extract_codex_plan_label_from_jwt)
        .or_else(|| {
            tokens
                .and_then(|t| t.get("access_token"))
                .and_then(Value::as_str)
                .and_then(extract_codex_plan_label_from_jwt)
        })
        .or_else(|| {
            if has_api_key && !has_access && !has_id {
                Some("API Key (auth.json)".to_owned())
            } else {
                None
            }
        });

    ProviderAuthStatus::Authenticated {
        plan_label,
        detail: None,
    }
}

fn probe_claude_credentials_in_dir(home_dir: &Path) -> Option<ProviderAuthStatus> {
    let creds_path = home_dir.join(".credentials.json");
    let json = read_bounded_json(&creds_path)?;
    let oauth = json.get("claudeAiOauth")?;
    let has_token = non_empty_json_string(oauth.get("accessToken"))
        || non_empty_json_string(oauth.get("refreshToken"));
    if !has_token {
        return None;
    }
    let plan_label = oauth
        .get("subscriptionType")
        .and_then(Value::as_str)
        .and_then(sanitize_plan_label);
    Some(ProviderAuthStatus::Authenticated {
        plan_label,
        detail: None,
    })
}

fn probe_gemini_auth_in_dir(home_dir: &Path, login_hint: &str) -> ProviderAuthStatus {
    if let Some(oauth) = read_bounded_json(&home_dir.join("oauth_creds.json"))
        && (non_empty_json_string(oauth.get("access_token"))
            || non_empty_json_string(oauth.get("refresh_token")))
    {
        return ProviderAuthStatus::Authenticated {
            plan_label: Some("Google Account".to_owned()),
            detail: None,
        };
    }

    if let Some(accounts) = read_bounded_json(&home_dir.join("google_accounts.json"))
        && non_empty_json_string(accounts.get("active"))
    {
        return ProviderAuthStatus::Authenticated {
            plan_label: Some("Google Account".to_owned()),
            detail: None,
        };
    }

    ProviderAuthStatus::Unauthenticated {
        hint: login_hint.to_owned(),
    }
}

fn is_non_empty_regular_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    !meta.file_type().is_symlink() && meta.is_file() && meta.len() > 0
}

fn probe_agy_auth_in_dir(
    home_dir: &Path,
    has_override: bool,
    login_hint: &str,
) -> ProviderAuthStatus {
    let mut candidate_dirs = vec![home_dir.to_path_buf()];
    if !has_override && let Some(user_home) = current_home_dir() {
        let fallback = user_home.join(".gemini").join("antigravity");
        if !candidate_dirs.contains(&fallback) {
            candidate_dirs.push(fallback);
        }
    }

    for dir in candidate_dirs {
        for filename in ["auth.json", "credentials.json", "oauth_creds.json"] {
            let path = dir.join(filename);
            if let Some(json) = read_bounded_json(&path)
                && json.as_object().is_some_and(|obj| !obj.is_empty())
            {
                return ProviderAuthStatus::Authenticated {
                    plan_label: Some("Antigravity".to_owned()),
                    detail: None,
                };
            }
        }
        // ファイル中身や PII は一切読まず、シンボリックリンク除外の通常ファイルかつ非空であることのみを検査する。
        for filename in ["antigravity_state.pbtxt", "conversation_summaries.db"] {
            let path = dir.join(filename);
            if is_non_empty_regular_file(&path) {
                return ProviderAuthStatus::Authenticated {
                    plan_label: Some("Google Account".to_owned()),
                    detail: None,
                };
            }
        }
    }

    ProviderAuthStatus::Unauthenticated {
        hint: login_hint.to_owned(),
    }
}

fn probe_opencode_auth_in_dir(
    home_dir: &Path,
    has_override: bool,
    login_hint: &str,
) -> ProviderAuthStatus {
    let mut candidate_files = vec![home_dir.join("auth.json")];
    if !has_override && let Some(user_home) = current_home_dir() {
        let xdg_auth = user_home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("auth.json");
        if !candidate_files.contains(&xdg_auth) {
            candidate_files.push(xdg_auth);
        }
    }

    for path in candidate_files {
        if let Some(json) = read_bounded_json(&path)
            && json.as_object().is_some_and(|obj| !obj.is_empty())
        {
            return ProviderAuthStatus::Authenticated {
                plan_label: Some("OpenCode".to_owned()),
                detail: None,
            };
        }
    }

    ProviderAuthStatus::Unauthenticated {
        hint: login_hint.to_owned(),
    }
}

/// Claude CLI `auth status` のプレーンテキストフォールバック判定。
///
/// `"not logged in"` / `"logged out"` / `"unauthenticated"` 等の否定表現を誤検知しない。
pub(crate) fn is_claude_auth_status_logged_in(ok: bool, output: &str) -> bool {
    if !ok {
        return false;
    }
    let lower = output.to_ascii_lowercase();
    for negative in [
        "not logged in",
        "logged out",
        "unauthenticated",
        "not authenticated",
        "login required",
        "\"loggedin\":false",
        "\"loggedin\": false",
    ] {
        if lower.contains(negative) {
            return false;
        }
    }
    lower.contains("logged in") || lower.contains("authenticated")
}

async fn probe_external_cli_auth(
    preset: &ExternalAgentPreset,
    resolved_binary: Option<&str>,
    home_dir_override: Option<&str>,
) -> ProviderAuthStatus {
    let login_hint = preset
        .login_hint
        .as_deref()
        .unwrap_or("公式 CLI でログインしてください");
    let has_override = home_dir_override.is_some_and(|raw| !raw.trim().is_empty());
    let home_dir = resolve_agent_home_dir(
        home_dir_override,
        preset.home_dir_env.as_deref(),
        preset.default_home_dir.as_deref(),
    );

    match preset.id.as_str() {
        "acp:codex" => match home_dir {
            Some(dir) => {
                let hint = login_hint.to_owned();
                tokio::task::spawn_blocking(move || probe_codex_auth_in_dir(&dir, &hint))
                    .await
                    .unwrap_or_else(|_| ProviderAuthStatus::Unauthenticated {
                        hint: login_hint.to_owned(),
                    })
            }
            None => ProviderAuthStatus::Unauthenticated {
                hint: login_hint.to_owned(),
            },
        },
        "claude-cli" => {
            if let Some(dir) = home_dir.clone()
                && let Ok(Some(status)) =
                    tokio::task::spawn_blocking(move || probe_claude_credentials_in_dir(&dir)).await
            {
                return status;
            }
            if let Some(bin) = resolved_binary
                && let Some((ok, output)) = run_cli_probe(
                    bin,
                    &["auth", "status"],
                    preset.home_dir_env.as_deref(),
                    home_dir_override,
                )
                .await
            {
                if let Ok(json) = serde_json::from_str::<Value>(&output) {
                    if json.get("loggedIn").and_then(Value::as_bool) == Some(true) {
                        let plan_label = json
                            .get("subscriptionType")
                            .and_then(Value::as_str)
                            .and_then(sanitize_plan_label);
                        return ProviderAuthStatus::Authenticated {
                            plan_label,
                            detail: None,
                        };
                    }
                    if json.get("loggedIn").and_then(Value::as_bool) == Some(false) {
                        return ProviderAuthStatus::Unauthenticated {
                            hint: login_hint.to_owned(),
                        };
                    }
                }
                if is_claude_auth_status_logged_in(ok, &output) {
                    return ProviderAuthStatus::Authenticated {
                        plan_label: None,
                        detail: None,
                    };
                }
            }
            ProviderAuthStatus::Unauthenticated {
                hint: login_hint.to_owned(),
            }
        }
        "acp:gemini" => match home_dir {
            Some(dir) => {
                let hint = login_hint.to_owned();
                tokio::task::spawn_blocking(move || probe_gemini_auth_in_dir(&dir, &hint))
                    .await
                    .unwrap_or_else(|_| ProviderAuthStatus::Unauthenticated {
                        hint: login_hint.to_owned(),
                    })
            }
            None => ProviderAuthStatus::Unauthenticated {
                hint: login_hint.to_owned(),
            },
        },
        "acp:agy" => match home_dir {
            Some(dir) => {
                let hint = login_hint.to_owned();
                tokio::task::spawn_blocking(move || {
                    probe_agy_auth_in_dir(&dir, has_override, &hint)
                })
                .await
                .unwrap_or_else(|_| ProviderAuthStatus::Unauthenticated {
                    hint: login_hint.to_owned(),
                })
            }
            None => ProviderAuthStatus::Unauthenticated {
                hint: login_hint.to_owned(),
            },
        },
        "acp:opencode" => match home_dir {
            Some(dir) => {
                let hint = login_hint.to_owned();
                tokio::task::spawn_blocking(move || {
                    probe_opencode_auth_in_dir(&dir, has_override, &hint)
                })
                .await
                .unwrap_or_else(|_| ProviderAuthStatus::Unauthenticated {
                    hint: login_hint.to_owned(),
                })
            }
            None => ProviderAuthStatus::Unauthenticated {
                hint: login_hint.to_owned(),
            },
        },
        _ => ProviderAuthStatus::Unauthenticated {
            hint: login_hint.to_owned(),
        },
    }
}

// -----------------------------------------------------------------------------
// 内蔵ハーネスプロバイダー（Ollama ライブモデル検出・Cloud IAM 読み取り専用検査）
// -----------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaTagModel>,
}

#[derive(Debug, Deserialize)]
struct OllamaTagModel {
    name: String,
}

fn build_ollama_tags_url(base_endpoint: Option<&str>) -> Result<Url, String> {
    let raw = base_endpoint.unwrap_or("http://127.0.0.1:11434/v1").trim();
    let mut parsed = validate_provider_endpoint_url(raw, true).map_err(|err| err.to_string())?;

    let trimmed_path = parsed.path().trim_end_matches('/');
    let root_path = trimmed_path.strip_suffix("/v1").unwrap_or(trimmed_path);
    let tags_path = format!("{root_path}/api/tags");
    parsed.set_path(&tags_path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed)
}

async fn probe_ollama_models(
    base_endpoint: Option<&str>,
    provider_id: &str,
) -> Result<Vec<ProviderModelDescriptor>, String> {
    let tags_url = build_ollama_tags_url(base_endpoint)?;
    let port = tags_url.port_or_known_default().unwrap_or(80);
    let host_for_lookup = match tags_url.host() {
        Some(Host::Domain(domain)) => domain.trim_end_matches('.').to_owned(),
        Some(Host::Ipv4(v4)) => v4.to_string(),
        Some(Host::Ipv6(v6)) => v6.to_string(),
        None => return Err("Ollama endpoint must contain a host".to_owned()),
    };

    // DNS 解決結果の全 IP が厳格ループバック（127.0.0.0/8 または ::1）であることを事前検証し、
    // resolve_to_addrs で接続先 IP を固定する（DNS リバインディング & プロキシ SSRF 遮断）。
    let resolved_addrs: Vec<SocketAddr> = tokio::net::lookup_host((host_for_lookup.as_str(), port))
        .await
        .map_err(|err| format!("failed to resolve Ollama host: {err}"))?
        .collect();
    if resolved_addrs.is_empty() {
        return Err("Ollama host resolved to no IP addresses".to_owned());
    }
    for addr in &resolved_addrs {
        if !is_strict_loopback_ip(addr.ip()) {
            return Err(format!(
                "SSRF blocked: Ollama host resolved to non-loopback IP {}",
                addr.ip()
            ));
        }
    }

    let mut client_builder = reqwest::Client::builder()
        .timeout(OLLAMA_PROBE_TIMEOUT)
        .no_proxy()
        .redirect(Policy::none());
    if let Some(Host::Domain(domain)) = tags_url.host() {
        client_builder = client_builder.resolve_to_addrs(domain, &resolved_addrs);
    }
    let client = client_builder
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))?;

    let mut resp = client
        .get(tags_url)
        .send()
        .await
        .map_err(|err| format!("Ollama サーバーへ接続できません: {err}"))?;

    if !resp.status().is_success() {
        return Err(format!("Ollama API returned HTTP {}", resp.status()));
    }

    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| format!("failed to read Ollama response: {err}"))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_OLLAMA_RESPONSE_BYTES {
            return Err("Ollama response exceeded 256 KiB limit".to_owned());
        }
        body.extend_from_slice(&chunk);
    }

    let parsed: OllamaTagsResponse = serde_json::from_slice(&body)
        .map_err(|err| format!("invalid Ollama /api/tags JSON: {err}"))?;

    let models = parsed
        .models
        .into_iter()
        .filter(|m| !m.name.trim().is_empty())
        .enumerate()
        .map(|(idx, m)| ProviderModelDescriptor {
            model_id: m.name.clone(),
            display_name: m.name,
            provider_id: provider_id.to_owned(),
            driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
            supports_reasoning: false,
            context_window_tokens: None,
            is_default: idx == 0,
            source: "live_probe".to_owned(),
        })
        .collect();

    Ok(models)
}

fn probe_cloud_iam_auth(provider_id: &str) -> ProviderAuthStatus {
    match provider_id {
        "bedrock" => {
            let has_env = [
                "AWS_ACCESS_KEY_ID",
                "AWS_PROFILE",
                "AWS_WEB_IDENTITY_TOKEN_FILE",
                "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
                "AWS_BEARER_TOKEN_BEDROCK",
            ]
            .iter()
            .any(|k| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty()));

            let has_file = current_home_dir().is_some_and(|home| {
                home.join(".aws").join("credentials").is_file()
                    || home.join(".aws").join("config").is_file()
            });

            if has_env || has_file {
                ProviderAuthStatus::Authenticated {
                    plan_label: Some("AWS IAM".to_owned()),
                    detail: None,
                }
            } else {
                ProviderAuthStatus::Unauthenticated {
                    hint: "AWS 認証情報（AWS_PROFILE / ~/.aws/credentials 等）を設定してください"
                        .to_owned(),
                }
            }
        }
        "vertex" => {
            let has_adc_env = std::env::var("GOOGLE_APPLICATION_CREDENTIALS")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .is_some_and(|p| Path::new(&p).is_file());

            let has_adc_file = current_home_dir().is_some_and(|home| {
                home.join(".config")
                    .join("gcloud")
                    .join("application_default_credentials.json")
                    .is_file()
            }) || std::env::var_os("APPDATA").is_some_and(|appdata| {
                PathBuf::from(appdata)
                    .join("gcloud")
                    .join("application_default_credentials.json")
                    .is_file()
            });

            if has_adc_env || has_adc_file {
                ProviderAuthStatus::Authenticated {
                    plan_label: Some("Google Cloud ADC".to_owned()),
                    detail: None,
                }
            } else {
                ProviderAuthStatus::Unauthenticated {
                    hint: "gcloud auth application-default login または GOOGLE_APPLICATION_CREDENTIALS を設定してください"
                        .to_owned(),
                }
            }
        }
        _ => ProviderAuthStatus::Unauthenticated {
            hint: "クラウド IAM 認証情報を設定してください".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_jwt(payload_json: &str) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(payload_json);
        format!("{header}.{payload}.signature_placeholder")
    }

    #[test]
    fn codex_jwt_extracts_non_pii_plan_only() {
        let jwt = make_jwt(
            r#"{
                "email": "secret-user@example.invalid",
                "sub": "auth0|private-subject-id",
                "https://api.openai.com/auth": {
                    "chatgpt_plan_type": "plus"
                }
            }"#,
        );

        let plan = extract_codex_plan_label_from_jwt(&jwt).expect("plan extracted");
        assert_eq!(plan, "ChatGPT Plus");
        assert!(!plan.contains("secret-user"));
        assert!(!plan.contains("example.invalid"));
        assert!(!plan.contains("private-subject"));

        let tmp = tempfile::tempdir().expect("tempdir");
        let auth_json = serde_json::json!({
            "tokens": {
                "access_token": "tok_should_never_leak",
                "id_token": jwt
            }
        });
        std::fs::write(
            tmp.path().join("auth.json"),
            serde_json::to_string(&auth_json).expect("serialize"),
        )
        .expect("write auth.json");

        let status = probe_codex_auth_in_dir(tmp.path(), "codex login");
        let debug_str = format!("{status:?}");
        let json_str = serde_json::to_string(&status).expect("serialize status");
        for output in [&debug_str, &json_str] {
            assert!(!output.contains("secret-user"), "PII leaked: {output}");
            assert!(!output.contains("example.invalid"), "PII leaked: {output}");
            assert!(!output.contains("private-subject"), "PII leaked: {output}");
            assert!(
                !output.contains("tok_should_never_leak"),
                "token leaked: {output}"
            );
        }
        assert_eq!(
            status,
            ProviderAuthStatus::Authenticated {
                plan_label: Some("ChatGPT Plus".to_owned()),
                detail: None,
            }
        );
    }

    #[test]
    fn semver_extractor_parses_cli_version_strings() {
        assert_eq!(
            extract_semver("codex-cli 0.174.0"),
            Some("v0.174.0".to_owned())
        );
        assert_eq!(
            extract_semver("v2.1.15 (Claude Code)"),
            Some("v2.1.15".to_owned())
        );
        assert_eq!(
            extract_semver("gemini-cli 1.4.2-beta.1"),
            Some("v1.4.2".to_owned())
        );
        assert_eq!(extract_semver("no version here"), None);
    }

    #[test]
    fn ollama_url_blocks_metadata_and_non_loopback_ssrf() {
        for blocked in [
            "http://169.254.169.254/latest",
            "http://metadata.google.internal/v1",
            "http://metadata.google.internal./v1",
            "http://[::ffff:169.254.169.254]/v1",
            "http://[::169.254.169.254]/v1",
            "http://[64:ff9b::a9fe:a9fe]/v1",
            "http://[::ffff:0:a9fe:a9fe]/v1",
            "http://0.1.2.3/v1",
            "http://user:pass@127.0.0.1:11434/v1",
            "http://127.0.0.1:11434/v1?x=1",
            "http://127.0.0.1:11434/v1#frag",
            "http://192.168.1.10:11434/v1",
            "file:///etc/passwd",
        ] {
            assert!(
                build_ollama_tags_url(Some(blocked)).is_err(),
                "expected SSRF block for {blocked}"
            );
        }

        let ok = build_ollama_tags_url(Some("http://127.0.0.1:11434/v1")).expect("local ok");
        assert_eq!(ok.as_str(), "http://127.0.0.1:11434/api/tags");
        let ok_v6 = build_ollama_tags_url(Some("http://[::1]:11434/v1")).expect("ipv6 local ok");
        assert_eq!(ok_v6.as_str(), "http://[::1]:11434/api/tags");
        let ok_host =
            build_ollama_tags_url(Some("http://localhost:11434/v1")).expect("localhost ok");
        assert_eq!(ok_host.as_str(), "http://localhost:11434/api/tags");
    }

    #[tokio::test]
    async fn cache_generation_prevents_stale_write_after_invalidation() {
        let storage = SqliteStorage::open_in_memory().await.expect("open db");
        let secrets = Arc::new(nexum_core::secrets::InMemorySecretStore::new());
        let service = ProviderConnectionService::new(storage, secrets, Vec::new(), HashMap::new());

        let start_gen = service.current_cache_generation();
        service.invalidate_cache().await;
        assert!(service.current_cache_generation() > start_gen);

        let stale = ProviderConnectionsListResult {
            providers: Vec::new(),
            checked_at_ms: 1234,
        };
        let wrote = service
            .store_cache_if_generation_matches(start_gen, stale)
            .await;
        assert!(!wrote, "stale generation must not overwrite cache");
        assert!(service.cache.read().await.is_none());

        let fresh_gen = service.current_cache_generation();
        let fresh = ProviderConnectionsListResult {
            providers: Vec::new(),
            checked_at_ms: 5678,
        };
        let wrote_fresh = service
            .store_cache_if_generation_matches(fresh_gen, fresh)
            .await;
        assert!(wrote_fresh, "current generation must write cache");
        assert_eq!(
            service.cache.read().await.as_ref().map(|c| c.checked_at_ms),
            Some(5678)
        );
    }

    #[test]
    fn remote_redaction_strips_local_paths_from_provider_views() {
        let mut result = ProviderConnectionsListResult {
            providers: vec![
                ProviderConnectionView {
                    provider_id: "acp:codex".to_owned(),
                    driver_id: "acp:codex".to_owned(),
                    kind: ProviderConnectionKind::PlanCli,
                    auth_layer: AuthLayer::PlanCli,
                    default_display_name: "Codex (ACP)".to_owned(),
                    display_name: "Codex (ACP)".to_owned(),
                    enabled: true,
                    usable: false,
                    installed: false,
                    detected_version: None,
                    latest_version: Some("v0.175.0".to_owned()),
                    update_available: Some(true),
                    update_supported: true,
                    update_command_label: Some(
                        "npm install -g @agentclientprotocol/codex-acp@latest".to_owned(),
                    ),
                    models_source: None,
                    resolved_binary_path: Some("/Users/alice/.local/bin/codex-acp".to_owned()),
                    default_command: Some("codex-acp".to_owned()),
                    binary_path_override: Some("/Users/alice/custom/codex-acp".to_owned()),
                    home_dir_env_name: Some("CODEX_HOME".to_owned()),
                    home_dir_override: Some("/Users/alice/.codex-work".to_owned()),
                    default_home_dir: Some("~/.codex".to_owned()),
                    usage_access_enabled: true,
                    has_api_key: false,
                    default_endpoint: None,
                    endpoint_override: None,
                    auth_status: ProviderAuthStatus::NotInstalled {
                        expected_command: "/Users/alice/custom/codex-acp".to_owned(),
                    },
                    login_command_hint: Some("codex login".to_owned()),
                    available_models: Vec::new(),
                    checked_at_ms: 1_700_000_000_000,
                },
                ProviderConnectionView {
                    provider_id: "ollama".to_owned(),
                    driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
                    kind: ProviderConnectionKind::Local,
                    auth_layer: AuthLayer::ApiKeyOrIam,
                    default_display_name: "Ollama".to_owned(),
                    display_name: "Ollama".to_owned(),
                    enabled: true,
                    usable: false,
                    installed: false,
                    detected_version: None,
                    latest_version: None,
                    update_available: None,
                    update_supported: false,
                    update_command_label: None,
                    models_source: None,
                    resolved_binary_path: None,
                    default_command: None,
                    binary_path_override: None,
                    home_dir_env_name: None,
                    home_dir_override: None,
                    default_home_dir: None,
                    usage_access_enabled: true,
                    has_api_key: false,
                    default_endpoint: Some("http://127.0.0.1:11434/v1".to_owned()),
                    endpoint_override: None,
                    auth_status: ProviderAuthStatus::Error {
                        message: "failed reading C:\\Users\\alice\\secret.json".to_owned(),
                    },
                    login_command_hint: None,
                    available_models: Vec::new(),
                    checked_at_ms: 1_700_000_000_000,
                },
            ],
            checked_at_ms: 1_700_000_000_000,
        };

        redact_list_result_for_remote(&mut result);

        let codex = &result.providers[0];
        assert!(codex.resolved_binary_path.is_none());
        assert!(codex.binary_path_override.is_none());
        assert!(codex.home_dir_override.is_none());
        assert!(!codex.update_supported);
        assert!(codex.update_command_label.is_none());
        assert_eq!(
            codex.auth_status,
            ProviderAuthStatus::NotInstalled {
                expected_command: "codex-acp".to_owned(),
            }
        );

        let json = serde_json::to_string(&result).expect("serialize redacted");
        assert!(
            !json.contains("alice"),
            "local username/path leaked: {json}"
        );
        assert!(!json.contains("C:\\\\Users"), "Windows path leaked: {json}");
    }

    #[test]
    fn claude_auth_status_fallback_rejects_negative_phrases() {
        assert!(!is_claude_auth_status_logged_in(true, "Not logged in"));
        assert!(!is_claude_auth_status_logged_in(
            true,
            "Status: You are not logged in to Claude"
        ));
        assert!(!is_claude_auth_status_logged_in(true, "Logged out"));
        assert!(!is_claude_auth_status_logged_in(
            true,
            "Error: unauthenticated"
        ));
        assert!(!is_claude_auth_status_logged_in(
            true,
            r#"{"loggedIn": false}"#
        ));
        assert!(!is_claude_auth_status_logged_in(false, "Logged in"));
        assert!(is_claude_auth_status_logged_in(
            true,
            "Logged in as Pro user"
        ));
    }

    #[test]
    fn agy_auth_probe_detects_non_empty_state_files_and_preserves_override_isolation() {
        let hint = "agy login";

        // 1. 空ディレクトリかつ has_override = true は既定 ~/.gemini/antigravity へフォールバックせず Unauthenticated。
        let empty_dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            probe_agy_auth_in_dir(empty_dir.path(), true, hint),
            ProviderAuthStatus::Unauthenticated {
                hint: hint.to_owned(),
            }
        );

        // 2. 0 バイト空ファイルは Unauthenticated 扱い。
        std::fs::write(empty_dir.path().join("antigravity_state.pbtxt"), b"").expect("write empty");
        std::fs::write(empty_dir.path().join("conversation_summaries.db"), b"")
            .expect("write empty");
        assert_eq!(
            probe_agy_auth_in_dir(empty_dir.path(), true, hint),
            ProviderAuthStatus::Unauthenticated {
                hint: hint.to_owned(),
            }
        );

        // 3. 非空の antigravity_state.pbtxt で Authenticated("Google Account")。
        let state_dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(state_dir.path().join("antigravity_state.pbtxt"), b"ok")
            .expect("write state");
        assert_eq!(
            probe_agy_auth_in_dir(state_dir.path(), true, hint),
            ProviderAuthStatus::Authenticated {
                plan_label: Some("Google Account".to_owned()),
                detail: None,
            }
        );

        // 4. 非空の conversation_summaries.db で Authenticated("Google Account")。
        let db_dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            db_dir.path().join("conversation_summaries.db"),
            b"SQLite format 3\0",
        )
        .expect("write db");
        assert_eq!(
            probe_agy_auth_in_dir(db_dir.path(), true, hint),
            ProviderAuthStatus::Authenticated {
                plan_label: Some("Google Account".to_owned()),
                detail: None,
            }
        );

        // 5. 同名ディレクトリは通常ファイルではないため Unauthenticated 扱い（全 3OS）。
        let dir_as_file = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir_as_file.path().join("antigravity_state.pbtxt"))
            .expect("create dir with state filename");
        assert_eq!(
            probe_agy_auth_in_dir(dir_as_file.path(), true, hint),
            ProviderAuthStatus::Unauthenticated {
                hint: hint.to_owned(),
            }
        );

        // 6. Unix 環境ではシンボリックリンク経由の状態ファイルを Unauthenticated 扱いとする。
        #[cfg(unix)]
        {
            let target_dir = tempfile::tempdir().expect("tempdir");
            let target_file = target_dir.path().join("real_state.pbtxt");
            std::fs::write(&target_file, b"ok").expect("write target");

            let symlink_dir = tempfile::tempdir().expect("tempdir");
            std::os::unix::fs::symlink(
                &target_file,
                symlink_dir.path().join("antigravity_state.pbtxt"),
            )
            .expect("create symlink");
            assert_eq!(
                probe_agy_auth_in_dir(symlink_dir.path(), true, hint),
                ProviderAuthStatus::Unauthenticated {
                    hint: hint.to_owned(),
                }
            );
        }
    }
}
