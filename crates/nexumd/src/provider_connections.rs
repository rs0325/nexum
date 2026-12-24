#![forbid(unsafe_code)]
//! プロバイダー接続設定・CLI/認証状態ライブ検出・利用可能モデルカタログサービス。
//!
//! - 外部 CLI（ACP / Claude Code CLI）と内蔵ハーネスプロバイダーを並列・非ブロッキングで検査する。
//! - 読み取り専用・無課金プローブのみを行い、平文トークン・API キー・メールアドレス等の PII を
//!   ログ・RPC レスポンス・キャッシュへ一切含めない。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use nexum_contracts::{
    AuthLayer, DaemonEvent, ErrorCode, ProviderAdapterKind, ProviderAuthScheme, ProviderAuthStatus,
    ProviderCliUpdateParams, ProviderCliUpdateResult, ProviderConnectionConfig,
    ProviderConnectionKind, ProviderConnectionTestResult, ProviderConnectionView,
    ProviderConnectionsListResult, ProviderModelDescriptor, ProviderModelsSource,
    ProviderPresetDescriptor,
};
use nexum_core::id::unix_time_ms;
use nexum_core::presets::{ExternalAgentPreset, load_builtin_external_agents};
use nexum_core::secrets::SecretStore;
use nexum_core::security::{
    is_strict_loopback_ip, sanitize_plan_cli_env, validate_provider_endpoint_url,
    validate_resolved_ip_not_private,
};
use nexum_drivers::runtime_override::{apply_home_dir_env, current_home_dir};
use nexum_drivers::{expand_tilde_path, find_executable};
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_storage::SqliteStorage;
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use url::{Host, Url};

const CLI_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CLI_MODELS_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CLI_UPDATE_TIMEOUT: Duration = Duration::from_secs(120);
const CLI_PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const OLLAMA_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_PROBE_FILE_BYTES: u64 = 64 * 1024;
const MAX_PROBE_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_CLI_UPDATE_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_CLI_UPDATE_MESSAGE_CHARS: usize = 400;
const MAX_OLLAMA_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_NPM_REGISTRY_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_LIVE_MODELS_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_OPENROUTER_LIVE_MODELS: usize = 80;
const CACHE_TTL_MS: u64 = 30_000;
const LATEST_VERSION_CACHE_TTL_MS: u64 = 30 * 60 * 1_000;
const LIVE_MODELS_CACHE_TTL_MS: u64 = 10 * 60 * 1_000;
const NPM_REGISTRY_HOST: &str = "registry.npmjs.org";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
struct CachedLatestVersion {
    version: Option<String>,
    fetched_at_ms: u64,
}

#[derive(Debug, Clone)]
struct CachedLiveModels {
    models: Vec<ProviderModelDescriptor>,
    source: ProviderModelsSource,
    fetched_at_ms: u64,
    fingerprint: String,
}

#[derive(Clone)]
struct ProbeRuntime {
    latest_version_cache: Arc<RwLock<HashMap<String, CachedLatestVersion>>>,
    live_models_cache: Arc<RwLock<HashMap<String, CachedLiveModels>>>,
    observed_driver_models: Arc<RwLock<HashMap<String, Vec<ProviderModelDescriptor>>>>,
    cache_generation: Arc<AtomicU64>,
    start_gen: u64,
    bypass_aux_cache: bool,
    remote_registry_probes_enabled: bool,
}

/// 同一プロバイダーへの CLI 更新同時実行を防止する RAII ロックガード。
struct CliUpdateLockGuard {
    updating: Arc<Mutex<HashSet<String>>>,
    provider_id: String,
}

impl Drop for CliUpdateLockGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.updating.lock() {
            guard.remove(&self.provider_id);
        }
    }
}

/// ライブ検出結果のキャッシュおよび単体/一括プローブを提供するサービス。
pub struct ProviderConnectionService {
    storage: SqliteStorage,
    secret_store: Arc<dyn SecretStore>,
    external_presets: Vec<ExternalAgentPreset>,
    builtin_providers: Vec<ProviderPresetDescriptor>,
    runtime_endpoint_overrides: HashMap<String, String>,
    cache: RwLock<Option<ProviderConnectionsListResult>>,
    cache_generation: Arc<AtomicU64>,
    latest_version_cache: Arc<RwLock<HashMap<String, CachedLatestVersion>>>,
    live_models_cache: Arc<RwLock<HashMap<String, CachedLiveModels>>>,
    observed_driver_models: Arc<RwLock<HashMap<String, Vec<ProviderModelDescriptor>>>>,
    updating_providers: Arc<Mutex<HashSet<String>>>,
    remote_registry_probes_enabled: bool,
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
            cache_generation: Arc::new(AtomicU64::new(0)),
            latest_version_cache: Arc::new(RwLock::new(HashMap::new())),
            live_models_cache: Arc::new(RwLock::new(HashMap::new())),
            observed_driver_models: Arc::new(RwLock::new(HashMap::new())),
            updating_providers: Arc::new(Mutex::new(HashSet::new())),
            remote_registry_probes_enabled: true,
        }
    }

    /// テスト向けにリモート npm レジストリ照会（最新版チェック）の有効/無効を切り替える。
    pub fn with_remote_registry_probes(mut self, enabled: bool) -> Self {
        self.remote_registry_probes_enabled = enabled;
        self
    }

    fn probe_runtime(&self, start_gen: u64, bypass_aux_cache: bool) -> ProbeRuntime {
        ProbeRuntime {
            latest_version_cache: Arc::clone(&self.latest_version_cache),
            live_models_cache: Arc::clone(&self.live_models_cache),
            observed_driver_models: Arc::clone(&self.observed_driver_models),
            cache_generation: Arc::clone(&self.cache_generation),
            start_gen,
            bypass_aux_cache,
            remote_registry_probes_enabled: self.remote_registry_probes_enabled,
        }
    }

    /// ライブ ACP セッション等で観測されたドライバー利用可能モデルを記録し、次回以降のビューへ反映する。
    pub async fn record_observed_driver_models(
        &self,
        driver_id: &str,
        models: Vec<ProviderModelDescriptor>,
    ) {
        let trimmed = driver_id.trim();
        if trimmed.is_empty() || models.is_empty() {
            return;
        }
        let mut guard = self.observed_driver_models.write().await;
        guard.insert(trimmed.to_owned(), models);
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
        self.latest_version_cache.write().await.clear();
        self.live_models_cache.write().await.clear();
        self.observed_driver_models.write().await.clear();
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

    /// キャッシュ済みプロバイダー接続一覧をピア共有向けに秘匿して O(1) で参照する（I/O・再プローブなし）。
    pub async fn peek_cached_for_peer(&self) -> Option<Vec<ProviderConnectionView>> {
        let guard = self.cache.read().await;
        let cached = guard.as_ref()?;
        Some(
            cached
                .providers
                .iter()
                .map(|view| {
                    let mut redacted = view.clone();
                    redact_view_for_peer(&mut redacted);
                    redacted
                })
                .collect(),
        )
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

        let runtime = self.probe_runtime(start_gen, false);

        for preset in &self.external_presets {
            let idx = index;
            index += 1;
            let preset = preset.clone();
            let config = configs.get(&preset.id).cloned();
            let rt = runtime.clone();
            join_set.spawn(async move {
                let view = probe_external_agent(&preset, config.as_ref(), &rt, checked_at_ms).await;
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
            let rt = runtime.clone();
            join_set.spawn(async move {
                let view = probe_builtin_provider(
                    &preset,
                    config.as_ref(),
                    secret_store.as_ref(),
                    runtime_ep.as_deref(),
                    &rt,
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
        let start_gen = self.cache_generation.load(Ordering::Acquire);
        let checked_at_ms = unix_time_ms();
        let config = self
            .storage
            .get_provider_connection(provider_id)
            .await
            .ok()
            .flatten();

        // 明示的な単体プローブ（接続テスト・個別再読込・CLI 更新後）では対象エントリの補助キャッシュを破棄・バイパスする。
        self.live_models_cache.write().await.remove(provider_id);
        if let Some(preset) = self.external_presets.iter().find(|p| p.id == provider_id) {
            let mut latest_guard = self.latest_version_cache.write().await;
            if let Some(pkg) = preset.npm_package.as_deref() {
                latest_guard.remove(pkg);
            }
            if let Some(pkg) = preset.version_npm_package.as_deref() {
                latest_guard.remove(pkg);
            }
        }

        let runtime = self.probe_runtime(start_gen, true);

        if let Some(preset) = self.external_presets.iter().find(|p| p.id == provider_id) {
            return Some(
                probe_external_agent(preset, config.as_ref(), &runtime, checked_at_ms).await,
            );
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
                    &runtime,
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

    /// 単一プロバイダーの外部 CLI を許可リスト方式で安全にアップデートする。
    pub async fn update_provider_cli(
        &self,
        provider_id: &str,
    ) -> Result<ProviderCliUpdateResult, (ErrorCode, String)> {
        let Some(preset) = self.external_presets.iter().find(|p| p.id == provider_id) else {
            if self
                .builtin_providers
                .iter()
                .any(|p| p.provider_id == provider_id)
            {
                return Err((
                    ErrorCode::InvalidParams,
                    "CLI update is only supported for external plan CLI providers".to_owned(),
                ));
            }
            return Err((
                ErrorCode::NotFound,
                format!("unknown provider_id: {provider_id}"),
            ));
        };

        let _lock_guard = {
            let mut guard = self.updating_providers.lock().map_err(|_| {
                (
                    ErrorCode::InternalError,
                    "failed to acquire CLI update lock".to_owned(),
                )
            })?;
            if !guard.insert(provider_id.to_owned()) {
                return Err((
                    ErrorCode::Conflict,
                    "CLI update is already in progress".to_owned(),
                ));
            }
            CliUpdateLockGuard {
                updating: Arc::clone(&self.updating_providers),
                provider_id: provider_id.to_owned(),
            }
        };

        let config = self
            .storage
            .get_provider_connection(provider_id)
            .await
            .ok()
            .flatten();
        let enabled = config.as_ref().is_none_or(|c| c.enabled);
        if !enabled {
            return Err((
                ErrorCode::InvalidParams,
                "provider is disabled; enable it before updating CLI".to_owned(),
            ));
        }

        let binary_path_override = config.as_ref().and_then(|c| c.binary_path.clone());
        let home_dir_override = config.as_ref().and_then(|c| c.home_dir.clone());
        let effective_command = binary_path_override
            .as_deref()
            .map(|raw| expand_tilde_path(raw).to_string_lossy().into_owned())
            .unwrap_or_else(|| preset.command.clone());

        let primary_cmd = effective_command.clone();
        let fallback_cmd = preset.version_fallback_command.clone();
        let need_npm = preset.npm_package.is_some();
        let (resolved_primary, resolved_fallback, resolved_npm) =
            tokio::task::spawn_blocking(move || {
                let primary = find_executable(&primary_cmd);
                let fallback = if primary.is_none() {
                    fallback_cmd.as_deref().and_then(find_executable)
                } else {
                    None
                };
                let npm = if need_npm {
                    find_executable("npm")
                } else {
                    None
                };
                (primary, fallback, npm)
            })
            .await
            .unwrap_or((None, None, None));

        let Some(plan) = resolve_cli_update_plan(
            preset,
            resolved_primary.as_deref(),
            resolved_fallback.is_some(),
            resolved_npm.as_deref(),
        ) else {
            return Err((
                ErrorCode::InvalidParams,
                "CLI update is not supported for this provider in the current environment"
                    .to_owned(),
            ));
        };

        let version_probe_cmd = resolved_primary
            .as_ref()
            .or(resolved_fallback.as_ref())
            .map(|p| p.to_string_lossy().into_owned());
        let previous_version = if let Some(bin) = version_probe_cmd.as_deref() {
            probe_cli_version(
                bin,
                preset.home_dir_env.as_deref(),
                home_dir_override.as_deref(),
            )
            .await
        } else {
            None
        };

        let (ok, raw_output) = execute_cli_update_command(
            &plan,
            preset.home_dir_env.as_deref(),
            home_dir_override.as_deref(),
        )
        .await;

        let sanitized_output = sanitize_cli_update_output(&raw_output);

        // 更新完了後は全キャッシュを破棄して最新状態を再プローブする。
        self.invalidate_cache().await;
        let updated_view = self
            .probe_single_provider(provider_id)
            .await
            .ok_or_else(|| {
                (
                    ErrorCode::InternalError,
                    format!("failed to re-probe provider after update: {provider_id}"),
                )
            })?;

        let new_version = updated_view.detected_version.clone();
        let message = if ok {
            if !sanitized_output.is_empty() {
                sanitized_output
            } else if let Some(ver) = new_version.as_deref() {
                format!("CLI を更新しました（{ver}）")
            } else {
                "CLI の更新が完了しました".to_owned()
            }
        } else if !sanitized_output.is_empty() {
            sanitized_output
        } else {
            "CLI の更新コマンドがエラーで終了しました".to_owned()
        };

        Ok(ProviderCliUpdateResult {
            provider_id: provider_id.to_owned(),
            ok,
            previous_version,
            new_version,
            command_display: plan.command_display,
            message,
            provider: updated_view,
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

/// `provider.connections.update_cli` RPC ハンドラ。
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

    let result = state
        .provider_connections
        .update_provider_cli(provider_id)
        .await
        .map_err(|(code, msg)| crate::rpc::RpcError::new(code, msg))?;

    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::ProviderConnectionsChanged {
                checked_at_ms: result.provider.checked_at_ms,
            },
        )
        .await;

    serde_json::to_value(result)
        .map_err(|err| crate::rpc::RpcError::new(ErrorCode::InternalError, err.to_string()))
}

/// リモート（`AuthContext::RemotePasskey` 等）へ返却するビューからホスト固有ローカルパス情報をマスクする。
pub fn redact_view_for_remote(view: &mut ProviderConnectionView) {
    view.resolved_binary_path = None;
    view.binary_path_override = None;
    view.home_dir_override = None;
    view.update_supported = false;
    view.update_command_label = None;
    if view
        .default_model_id
        .as_deref()
        .is_some_and(looks_like_local_path)
    {
        view.default_model_id = None;
    }
    if view
        .default_reasoning_effort
        .as_deref()
        .is_some_and(looks_like_local_path)
    {
        view.default_reasoning_effort = None;
    }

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

/// PC グループ（ピア共有）向けにローカルパス・エンドポイント上書き・ローカルパス形式のモデル ID を秘匿する。
pub fn redact_view_for_peer(view: &mut ProviderConnectionView) {
    redact_view_for_remote(view);
    view.default_home_dir = None;
    view.endpoint_override = None;
    if looks_like_local_path(&view.display_name) {
        view.display_name = view.default_display_name.clone();
    }
    if let ProviderAuthStatus::Error { message } = &mut view.auth_status {
        *message = "プロバイダー接続エラーが発生しました".to_owned();
    }
    view.available_models
        .retain(|m| !looks_like_local_path(&m.model_id));
    for model in &mut view.available_models {
        if looks_like_local_path(&model.display_name) {
            model.display_name = model.model_id.clone();
        }
    }
}

fn has_windows_drive_prefix(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
}

fn looks_like_local_path(value: &str) -> bool {
    value.starts_with(['/', '~', '.'])
        || value.contains('\\')
        || has_windows_drive_prefix(value)
        || contains_local_path_hint(value)
}

fn contains_local_path_hint(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains(":\\")
        || lower.contains(":/")
        || lower.contains("file:")
        || lower.contains("/users/")
        || lower.contains("/home/")
        || lower.contains("/usr/")
        || lower.contains("/opt/")
        || lower.contains("/var/")
        || lower.contains("/etc/")
        || lower.contains("/tmp/")
        || lower.contains("/mnt/")
        || lower.contains("\\\\")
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
    runtime: &ProbeRuntime,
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
    let need_npm = enabled && preset.npm_package.is_some();
    let (resolved_primary, resolved_fallback, resolved_npm) =
        tokio::task::spawn_blocking(move || {
            let primary = find_executable(&primary_cmd_for_blocking);
            let fallback = if primary.is_none() {
                fallback_cmd_for_blocking
                    .as_deref()
                    .and_then(find_executable)
            } else {
                None
            };
            let npm = if need_npm {
                find_executable("npm")
            } else {
                None
            };
            (primary, fallback, npm)
        })
        .await
        .unwrap_or((None, None, None));

    let installed = resolved_primary.is_some();
    let resolved_binary_path = resolved_primary
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());

    let version_probe_cmd = resolved_primary
        .as_ref()
        .or(resolved_fallback.as_ref())
        .map(|p| p.to_string_lossy().into_owned());

    let version_npm_pkg =
        select_version_npm_package(preset, installed, resolved_fallback.is_some());

    let detected_version_fut = async {
        if enabled && let Some(bin) = version_probe_cmd.as_deref() {
            probe_cli_version(
                bin,
                preset.home_dir_env.as_deref(),
                home_dir_override.as_deref(),
            )
            .await
        } else {
            None
        }
    };

    let latest_version_fut = async {
        if enabled
            && (installed || resolved_fallback.is_some())
            && runtime.remote_registry_probes_enabled
            && let Some(pkg) = version_npm_pkg
        {
            fetch_latest_npm_version_cached(pkg, runtime, checked_at_ms).await
        } else {
            None
        }
    };

    let auth_status_fut = async {
        if !enabled {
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
        }
    };

    let (detected_version, latest_version, auth_status) =
        tokio::join!(detected_version_fut, latest_version_fut, auth_status_fut);

    let update_available = match (detected_version.as_deref(), latest_version.as_deref()) {
        (Some(cur), Some(lat)) => {
            compare_version_strings(cur, lat).map(|ord| ord == std::cmp::Ordering::Less)
        }
        _ => None,
    };

    let update_plan = if enabled {
        resolve_cli_update_plan(
            preset,
            resolved_primary.as_deref(),
            resolved_fallback.is_some(),
            resolved_npm.as_deref(),
        )
    } else {
        None
    };
    let update_supported = enabled && update_plan.is_some();
    let update_command_label = if update_supported {
        update_plan.map(|p| p.command_display)
    } else {
        None
    };

    let usable =
        enabled && installed && matches!(auth_status, ProviderAuthStatus::Authenticated { .. });

    let (available_models, models_source, default_model_id, default_reasoning_effort) = if usable {
        let (mut models, mut source) = resolve_external_agent_models(
            preset,
            resolved_binary_path.as_deref(),
            home_dir_override.as_deref(),
            runtime,
            checked_at_ms,
        )
        .await;
        let preset_for_blocking = preset.clone();
        let home_for_blocking = home_dir_override.clone();
        let local_defaults = tokio::task::spawn_blocking(move || {
            discover_cli_local_defaults(&preset_for_blocking, home_for_blocking.as_deref())
        })
        .await
        .unwrap_or_default();
        let (model_id, effort) =
            apply_cli_local_defaults(preset, &mut models, &mut source, local_defaults);
        (models, Some(source), model_id, effort)
    } else {
        (Vec::new(), None, None, None)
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
        latest_version,
        update_available,
        update_supported,
        update_command_label,
        models_source,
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
        default_model_id,
        default_reasoning_effort,
        checked_at_ms,
    }
}

async fn probe_builtin_provider(
    preset: &ProviderPresetDescriptor,
    config: Option<&ProviderConnectionConfig>,
    secret_store: &dyn SecretStore,
    runtime_endpoint_override: Option<&str>,
    runtime: &ProbeRuntime,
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

    let stored_api_key = if matches!(
        preset.auth_scheme,
        ProviderAuthScheme::KeyringApiKey | ProviderAuthScheme::CloudIam
    ) {
        secret_store
            .get_provider_key(&preset.provider_id)
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    let has_api_key = stored_api_key.is_some();

    let (installed, auth_status, live_models): (
        bool,
        ProviderAuthStatus,
        Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)>,
    ) = if !enabled {
        (true, ProviderAuthStatus::Disabled, None)
    } else {
        match preset.auth_scheme {
            ProviderAuthScheme::KeyringApiKey => {
                if let Some(api_key) = stored_api_key.as_ref() {
                    let discovered = discover_live_builtin_models_cached(
                        preset,
                        effective_endpoint,
                        api_key.expose_secret(),
                        runtime,
                        checked_at_ms,
                    )
                    .await;
                    let status = ProviderAuthStatus::Authenticated {
                        plan_label: Some("API Key".to_owned()),
                        detail: None,
                    };
                    (true, status, discovered)
                } else {
                    let status = ProviderAuthStatus::Unauthenticated {
                        hint: "OS キーリングに API キーを登録してください".to_owned(),
                    };
                    (true, status, None)
                }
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
                            Some((models, ProviderModelsSource::Live)),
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

    let (available_models, models_source) = if usable {
        if let Some((models, source)) = live_models {
            (models, Some(source))
        } else {
            (
                builtin_preset_models(preset),
                Some(ProviderModelsSource::Preset),
            )
        }
    } else {
        (Vec::new(), None)
    };
    let default_model_id = fallback_default_model_id(&available_models);
    let default_reasoning_effort = None;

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
        models_source,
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
        default_model_id,
        default_reasoning_effort,
        checked_at_ms,
    }
}

fn builtin_preset_models(preset: &ProviderPresetDescriptor) -> Vec<ProviderModelDescriptor> {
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

// -----------------------------------------------------------------------------
// 外部 CLI バイナリ解決・バージョン抽出・認証プローブ（非 PII・読み取り専用）
// -----------------------------------------------------------------------------

/// パイプを途中で閉じずに EOF まで読み切り、先頭 `max_bytes` のみ保持する。
///
/// 出力の多い子プロセスが `SIGPIPE` / `ERROR_BROKEN_PIPE` で異常終了するのを防ぐ。
async fn drain_stream_bounded<R>(mut stream: R, max_bytes: usize) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = Vec::with_capacity(max_bytes.min(8 * 1024));
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < max_bytes {
                    let remaining = max_bytes - buf.len();
                    let to_copy = n.min(remaining);
                    buf.extend_from_slice(&chunk[..to_copy]);
                }
            }
        }
    }
    buf
}

async fn run_cli_probe(
    binary: &str,
    args: &[&str],
    home_dir_env: Option<&str>,
    home_dir_override: Option<&str>,
) -> Option<(bool, String)> {
    run_cli_probe_with_timeout(
        binary,
        args,
        home_dir_env,
        home_dir_override,
        CLI_PROBE_TIMEOUT,
        MAX_PROBE_OUTPUT_BYTES,
    )
    .await
}

async fn run_cli_probe_split_streams(
    binary: &str,
    args: &[&str],
    home_dir_env: Option<&str>,
    home_dir_override: Option<&str>,
    timeout: Duration,
    max_output_bytes: usize,
) -> Option<(bool, String, String)> {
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
        match stdout {
            Some(s) => drain_stream_bounded(s, max_output_bytes).await,
            None => Vec::new(),
        }
    });
    let mut err_task = tokio::spawn(async move {
        match stderr {
            Some(s) => drain_stream_bounded(s, max_output_bytes).await,
            None => Vec::new(),
        }
    });

    let status = match tokio::time::timeout(timeout, child.wait()).await {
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

    let stdout_text = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).into_owned();
    Some((status.success(), stdout_text, stderr_text))
}

async fn run_cli_probe_with_timeout(
    binary: &str,
    args: &[&str],
    home_dir_env: Option<&str>,
    home_dir_override: Option<&str>,
    timeout: Duration,
    max_output_bytes: usize,
) -> Option<(bool, String)> {
    let (ok, mut combined, stderr_text) = run_cli_probe_split_streams(
        binary,
        args,
        home_dir_env,
        home_dir_override,
        timeout,
        max_output_bytes,
    )
    .await?;
    if !stderr_text.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&stderr_text);
    }
    if combined.len() > max_output_bytes {
        let mut end = max_output_bytes;
        while end > 0 && !combined.is_char_boundary(end) {
            end -= 1;
        }
        combined.truncate(end);
    }
    Some((ok, combined))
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

fn is_valid_semver_prerelease(pre: &str) -> bool {
    !pre.is_empty()
        && pre.split('.').all(|ident| {
            !ident.is_empty()
                && ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// 出力テキストから最初の semver（例: `v0.174.0`, `v1.4.2-beta.1`）を抽出する（`+build` は除外し `-prerelease` は保持）。
pub(crate) fn extract_semver(text: &str) -> Option<String> {
    for token in text.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\'')
    }) {
        let stripped = token
            .strip_prefix('v')
            .or_else(|| token.strip_prefix('V'))
            .unwrap_or(token);
        let without_build = stripped.split('+').next().unwrap_or("");
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };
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
            if let Some(prerelease) = pre
                && is_valid_semver_prerelease(prerelease)
            {
                return Some(format!("v{core}-{prerelease}"));
            }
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

/// `agy login --status` の終了結果と出力から認証状態を判定する。
///
/// 判定不能な出力（旧 CLI で `--status` フラグ未対応・空出力・ヘルプ表示など）の場合は `None` を返し、
/// 呼び出し側でディレクトリベースのフォールバック判定へ移行できるようにする。
/// メールアドレス等の個人情報は一切結果へ含めない。
pub(crate) fn parse_agy_login_status_output(
    ok: bool,
    output: &str,
    login_hint: &str,
) -> Option<ProviderAuthStatus> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for negative in [
        "not signed in",
        "please sign in",
        "not logged in",
        "logged out",
        "unauthenticated",
        "not authenticated",
        "login required",
        "unauthorized",
        "authentication required",
        "not authorized",
        "no credentials",
        "credentials expired",
        "token expired",
    ] {
        if lower.contains(negative) {
            return Some(ProviderAuthStatus::Unauthenticated {
                hint: login_hint.to_owned(),
            });
        }
    }
    if ok && !lower.contains("usage:") {
        for positive in [
            "signed in",
            "logged in",
            "authenticated",
            "google oauth",
            "active account",
        ] {
            if lower.contains(positive) {
                return Some(ProviderAuthStatus::Authenticated {
                    plan_label: Some("Google Account".to_owned()),
                    detail: None,
                });
            }
        }
    }
    None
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
        "acp:agy" => {
            if let Some(bin) = resolved_binary
                && let Some((ok, output)) = run_cli_probe(
                    bin,
                    &["login", "--status"],
                    preset.home_dir_env.as_deref(),
                    home_dir_override,
                )
                .await
                && let Some(status) = parse_agy_login_status_output(ok, &output, login_hint)
            {
                return status;
            }
            match home_dir {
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
            }
        }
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

// -----------------------------------------------------------------------------
// 動的最新版チェック・SemVer 比較・SSRF 防御付きライブモデル取得・安全 CLI 更新
// -----------------------------------------------------------------------------

/// 外部 CLI の最新版チェック対象 npm パッケージを選定する。
///
/// プライマリバイナリ（例: `codex-acp`）が導入済みの場合は `preset.npm_package` を優先し、
/// 未導入かつフォールバックバイナリ（例: `codex`）のみ導入済みの場合に `preset.version_npm_package` へフォールバックする。
pub(crate) fn select_version_npm_package(
    preset: &ExternalAgentPreset,
    primary_installed: bool,
    fallback_installed: bool,
) -> Option<&str> {
    if primary_installed {
        preset
            .npm_package
            .as_deref()
            .or(preset.version_npm_package.as_deref())
    } else if fallback_installed {
        preset
            .version_npm_package
            .as_deref()
            .or(preset.npm_package.as_deref())
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrereleaseIdent {
    Numeric(u64),
    AlphaNum(String),
}

impl Ord for PrereleaseIdent {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNum(_)) => Ordering::Less,
            (Self::AlphaNum(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNum(a), Self::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PrereleaseIdent {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSemver {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<PrereleaseIdent>,
}

impl Ord for ParsedSemver {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let core_ord =
            (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        if core_ord != Ordering::Equal {
            return core_ord;
        }
        match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
            (true, true) => Ordering::Equal,
            (false, true) => Ordering::Less,
            (true, false) => Ordering::Greater,
            (false, false) => {
                for (a, b) in self.prerelease.iter().zip(other.prerelease.iter()) {
                    let ord = a.cmp(b);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                self.prerelease.len().cmp(&other.prerelease.len())
            }
        }
    }
}

impl PartialOrd for ParsedSemver {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_semver(raw: &str) -> Option<ParsedSemver> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = stripped.split('+').next().unwrap_or("");
    let (core, pre_raw) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let maj = parts.next()?;
    let min = parts.next()?;
    let pat_opt = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let pat = pat_opt.unwrap_or("0");
    if maj.is_empty() || min.is_empty() || pat.is_empty() {
        return None;
    }
    let major = maj.parse::<u64>().ok()?;
    let minor = min.parse::<u64>().ok()?;
    let patch = pat.parse::<u64>().ok()?;

    let mut prerelease = Vec::new();
    if let Some(pre) = pre_raw {
        if !is_valid_semver_prerelease(pre) {
            return None;
        }
        for ident in pre.split('.') {
            if ident.bytes().all(|b| b.is_ascii_digit()) {
                let num = ident.parse::<u64>().ok()?;
                prerelease.push(PrereleaseIdent::Numeric(num));
            } else {
                prerelease.push(PrereleaseIdent::AlphaNum(ident.to_owned()));
            }
        }
    }

    Some(ParsedSemver {
        major,
        minor,
        patch,
        prerelease,
    })
}

/// 2 つのバージョン文字列を SemVer 2.0.0 規約（プレリリース優先度含む）で大小比較する。
///
/// 先頭の `v`/`V`・2 桁表記（例: `1.6` → `1.6.0`）・ビルドメタデータ（`+build`）も寛容に扱う。
pub(crate) fn compare_version_strings(current: &str, latest: &str) -> Option<std::cmp::Ordering> {
    let cur = parse_semver(current)?;
    let lat = parse_semver(latest)?;
    Some(cur.cmp(&lat))
}

/// npm パッケージ名が厳格な許可パターン `^(@[a-z0-9][a-z0-9._-]*/)?[a-z0-9][a-z0-9._-]*$` に適合するか検証する。
pub(crate) fn is_valid_npm_package_name(pkg: &str) -> bool {
    if pkg.is_empty() || pkg.len() > 214 || pkg.contains("..") {
        return false;
    }
    let is_segment = |seg: &str| -> bool {
        let bytes = seg.as_bytes();
        let Some(&first) = bytes.first() else {
            return false;
        };
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return false;
        }
        bytes.iter().all(|&b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
    };

    if let Some(rest) = pkg.strip_prefix('@') {
        let Some((scope, name)) = rest.split_once('/') else {
            return false;
        };
        if name.contains('/') {
            return false;
        }
        is_segment(scope) && is_segment(name)
    } else {
        if pkg.contains('/') {
            return false;
        }
        is_segment(pkg)
    }
}

/// `update_args` が安全な ASCII サブコマンド引数配列か検証する（最大 4 個、シェルメタ文字不可）。
pub(crate) fn is_valid_update_args(args: &[String]) -> bool {
    if args.is_empty() || args.len() > 4 {
        return false;
    }
    args.iter().all(|arg| {
        !arg.is_empty()
            && arg.len() <= 64
            && arg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// `registry.npmjs.org` の最新版取得 URL を構築する（HTTPS 固定・ホスト厳格一致）。
pub(crate) fn build_npm_registry_latest_url(pkg: &str) -> Result<Url, String> {
    if !is_valid_npm_package_name(pkg) {
        return Err(format!("invalid npm package name: {pkg}"));
    }
    let raw = format!("https://{NPM_REGISTRY_HOST}/{pkg}/latest");
    let parsed = Url::parse(&raw).map_err(|err| format!("invalid npm registry url: {err}"))?;
    if parsed.scheme() != "https" || parsed.host_str() != Some(NPM_REGISTRY_HOST) {
        return Err("npm registry URL host/scheme mismatch".to_owned());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("npm registry URL must not have query or fragment".to_owned());
    }
    Ok(parsed)
}

async fn store_latest_version_if_generation_matches(
    cache: &Arc<RwLock<HashMap<String, CachedLatestVersion>>>,
    cache_generation: &AtomicU64,
    start_gen: u64,
    pkg: &str,
    version: Option<String>,
    now_ms: u64,
) -> bool {
    let mut guard = cache.write().await;
    if cache_generation.load(Ordering::Acquire) == start_gen {
        guard.insert(
            pkg.to_owned(),
            CachedLatestVersion {
                version,
                fetched_at_ms: now_ms,
            },
        );
        true
    } else {
        false
    }
}

async fn fetch_latest_npm_version_cached(
    pkg: &str,
    runtime: &ProbeRuntime,
    now_ms: u64,
) -> Option<String> {
    if !is_valid_npm_package_name(pkg) {
        return None;
    }
    if !runtime.bypass_aux_cache {
        let guard = runtime.latest_version_cache.read().await;
        if let Some(entry) = guard.get(pkg)
            && now_ms.saturating_sub(entry.fetched_at_ms) < LATEST_VERSION_CACHE_TTL_MS
        {
            return entry.version.clone();
        }
    }

    let version = fetch_latest_npm_version(pkg).await;
    // 成功時かつキャッシュ世代一致時のみ 30 分キャッシュし、オフライン・一時障害時は次回の明示更新で再試行できるようにする。
    if version.is_some() {
        let _ = store_latest_version_if_generation_matches(
            &runtime.latest_version_cache,
            &runtime.cache_generation,
            runtime.start_gen,
            pkg,
            version.clone(),
            now_ms,
        )
        .await;
    }
    version
}

async fn fetch_latest_npm_version(pkg: &str) -> Option<String> {
    let url = build_npm_registry_latest_url(pkg).ok()?;
    let json = fetch_bounded_json_ssrf_safe(
        &url,
        false,
        &[("accept", "application/json")],
        REMOTE_PROBE_TIMEOUT,
        MAX_NPM_REGISTRY_RESPONSE_BYTES,
    )
    .await
    .ok()?;
    json.get("version")
        .and_then(Value::as_str)
        .and_then(extract_semver)
}

fn is_blocked_lan_endpoint_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_this_network = octets[0] == 0; // 0.0.0.0/8
    // Alibaba Cloud メタデータエンドポイント（100.100.100.200）のみ遮断し、
    // その他の 100.64.0.0/10（Tailscale 等）は openai-compatible 用に維持する。
    let is_alibaba_imds = octets == [100, 100, 100, 200];
    is_this_network
        || is_alibaba_imds
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
}

fn is_blocked_lan_endpoint_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_lan_endpoint_ipv4(v4);
    }
    let segments = ip.segments();
    if segments[0..6] == [0, 0, 0, 0, 0, 0] && (segments[6] != 0 || segments[7] > 1) {
        let v4 = Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            (segments[6] & 0xff) as u8,
            (segments[7] >> 8) as u8,
            (segments[7] & 0xff) as u8,
        );
        return is_blocked_lan_endpoint_ipv4(v4);
    }
    let is_link_local = (segments[0] & 0xffc0) == 0xfe80; // fe80::/10
    let is_aws_imds_v6 = segments[0] == 0xfd00 && segments[1] == 0x0ec2; // fd00:ec2::/32
    let is_nat64_well_known =
        segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0, 0, 0, 0];
    let is_nat64_local = segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001;
    let is_ipv4_translated =
        segments[0..4] == [0, 0, 0, 0] && segments[4] == 0xffff && segments[5] == 0;

    ip.is_unspecified()
        || ip.is_multicast()
        || is_link_local
        || is_aws_imds_v6
        || is_nat64_well_known
        || is_nat64_local
        || is_ipv4_translated
}

pub(crate) fn is_blocked_lan_endpoint_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_lan_endpoint_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_lan_endpoint_ipv6(v6),
    }
}

/// DNS 固定・リダイレクト禁止・応答サイズ上限付きの SSRF 防御 HTTP JSON フェッチャ。
async fn fetch_bounded_json_ssrf_safe(
    url: &Url,
    allow_private_lan: bool,
    headers: &[(&str, &str)],
    timeout: Duration,
    max_bytes: usize,
) -> Result<Value, String> {
    let validated =
        validate_provider_endpoint_url(url.as_str(), false).map_err(|err| err.to_string())?;
    if !allow_private_lan && validated.scheme() != "https" {
        return Err(format!(
            "HTTPS is required for remote endpoint (got '{}')",
            validated.scheme()
        ));
    }

    let port = validated.port_or_known_default().unwrap_or(443);
    let host_for_lookup = match validated.host() {
        Some(Host::Domain(domain)) => domain.trim_end_matches('.').to_owned(),
        Some(Host::Ipv4(v4)) => v4.to_string(),
        Some(Host::Ipv6(v6)) => v6.to_string(),
        None => return Err("endpoint URL must contain a host".to_owned()),
    };

    let resolved_addrs: Vec<SocketAddr> = tokio::net::lookup_host((host_for_lookup.as_str(), port))
        .await
        .map_err(|err| format!("failed to resolve host: {err}"))?
        .collect();
    if resolved_addrs.is_empty() {
        return Err("host resolved to no IP addresses".to_owned());
    }

    for addr in &resolved_addrs {
        if allow_private_lan {
            if is_blocked_lan_endpoint_ip(addr.ip()) {
                return Err(format!(
                    "SSRF blocked: metadata/reserved IP is not allowed ({})",
                    addr.ip()
                ));
            }
        } else {
            validate_resolved_ip_not_private(addr.ip()).map_err(|err| err.to_string())?;
        }
    }

    let mut client_builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(Policy::none());
    if allow_private_lan {
        client_builder = client_builder.no_proxy();
    }
    if let Some(Host::Domain(domain)) = validated.host() {
        client_builder = client_builder.resolve_to_addrs(domain, &resolved_addrs);
    }
    let client = client_builder
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))?;

    let mut req = client.get(validated);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }

    let mut resp = req
        .send()
        .await
        .map_err(|err| format!("HTTP request failed: {err}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP error status {}", resp.status()));
    }

    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| format!("failed to read HTTP response: {err}"))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("HTTP response exceeded {max_bytes} byte limit"));
        }
        body.extend_from_slice(&chunk);
    }

    serde_json::from_slice(&body).map_err(|err| format!("invalid JSON response: {err}"))
}

pub(crate) fn build_provider_models_url(base_endpoint: &str) -> Result<Url, String> {
    let mut parsed =
        validate_provider_endpoint_url(base_endpoint, false).map_err(|err| err.to_string())?;
    let trimmed_path = parsed.path().trim_end_matches('/');
    let models_path = if trimmed_path.ends_with("/models") {
        trimmed_path.to_owned()
    } else {
        format!("{trimmed_path}/models")
    };
    parsed.set_path(&models_path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed)
}

/// API キー原値を一切含まないライブモデルキャッシュ用フィンガープリントを生成する。
pub(crate) fn build_live_models_cache_fingerprint(
    endpoint: &str,
    api_key: &str,
    cache_gen: u64,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"nexum-live-models-v1:");
    hasher.update(api_key.as_bytes());
    let key_digest = hex::encode(hasher.finalize());
    format!("{}|key:{key_digest}|gen:{cache_gen}", endpoint.trim())
}

async fn store_live_models_if_generation_matches(
    cache: &Arc<RwLock<HashMap<String, CachedLiveModels>>>,
    cache_generation: &AtomicU64,
    start_gen: u64,
    provider_id: &str,
    entry: CachedLiveModels,
) -> bool {
    let mut guard = cache.write().await;
    if cache_generation.load(Ordering::Acquire) == start_gen {
        guard.insert(provider_id.to_owned(), entry);
        true
    } else {
        false
    }
}

async fn discover_live_builtin_models_cached(
    preset: &ProviderPresetDescriptor,
    effective_endpoint: Option<&str>,
    api_key: &str,
    runtime: &ProbeRuntime,
    now_ms: u64,
) -> Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)> {
    let endpoint = effective_endpoint?;
    let fingerprint = build_live_models_cache_fingerprint(endpoint, api_key, runtime.start_gen);
    if !runtime.bypass_aux_cache {
        let guard = runtime.live_models_cache.read().await;
        if let Some(entry) = guard.get(&preset.provider_id)
            && entry.fingerprint == fingerprint
            && now_ms.saturating_sub(entry.fetched_at_ms) < LIVE_MODELS_CACHE_TTL_MS
        {
            return Some((entry.models.clone(), entry.source));
        }
    }

    let discovered = discover_live_builtin_models(preset, endpoint, api_key).await?;
    let _ = store_live_models_if_generation_matches(
        &runtime.live_models_cache,
        &runtime.cache_generation,
        runtime.start_gen,
        &preset.provider_id,
        CachedLiveModels {
            models: discovered.0.clone(),
            source: discovered.1,
            fetched_at_ms: now_ms,
            fingerprint,
        },
    )
    .await;
    Some(discovered)
}

fn live_models_adapter_request_config(adapter_kind: ProviderAdapterKind) -> Option<bool> {
    match adapter_kind {
        ProviderAdapterKind::OpenAi
        | ProviderAdapterKind::Anthropic
        | ProviderAdapterKind::Gemini
        | ProviderAdapterKind::OpenRouter => Some(false),
        ProviderAdapterKind::OpenAiCompatible => Some(true),
        ProviderAdapterKind::Ollama
        | ProviderAdapterKind::Bedrock
        | ProviderAdapterKind::Vertex => None,
    }
}

pub(crate) fn parse_live_builtin_models_by_adapter(
    preset: &ProviderPresetDescriptor,
    json: &Value,
) -> Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)> {
    match preset.adapter_kind {
        ProviderAdapterKind::OpenAi => parse_openai_models_json(preset, json),
        ProviderAdapterKind::Anthropic => parse_anthropic_models_json(preset, json),
        ProviderAdapterKind::Gemini => parse_gemini_models_json(preset, json),
        ProviderAdapterKind::OpenRouter => parse_openrouter_models_json(preset, json),
        ProviderAdapterKind::OpenAiCompatible => parse_openai_compatible_models_json(preset, json),
        ProviderAdapterKind::Ollama
        | ProviderAdapterKind::Bedrock
        | ProviderAdapterKind::Vertex => None,
    }
}

async fn discover_live_builtin_models(
    preset: &ProviderPresetDescriptor,
    effective_endpoint: &str,
    api_key: &str,
) -> Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)> {
    let allow_private_lan = live_models_adapter_request_config(preset.adapter_kind)?;
    let url = build_provider_models_url(effective_endpoint).ok()?;
    let bearer = format!("Bearer {api_key}");

    let headers: Vec<(&str, &str)> = match preset.adapter_kind {
        ProviderAdapterKind::OpenAi
        | ProviderAdapterKind::OpenRouter
        | ProviderAdapterKind::OpenAiCompatible => vec![
            ("authorization", bearer.as_str()),
            ("accept", "application/json"),
        ],
        ProviderAdapterKind::Anthropic => vec![
            ("x-api-key", api_key),
            ("anthropic-version", "2023-06-01"),
            ("accept", "application/json"),
        ],
        ProviderAdapterKind::Gemini => {
            vec![("x-goog-api-key", api_key), ("accept", "application/json")]
        }
        ProviderAdapterKind::Ollama
        | ProviderAdapterKind::Bedrock
        | ProviderAdapterKind::Vertex => {
            return None;
        }
    };

    let json = fetch_bounded_json_ssrf_safe(
        &url,
        allow_private_lan,
        &headers,
        REMOTE_PROBE_TIMEOUT,
        MAX_LIVE_MODELS_RESPONSE_BYTES,
    )
    .await
    .ok()?;

    parse_live_builtin_models_by_adapter(preset, &json)
}

fn derive_model_display_name(model_id: &str) -> String {
    let cleaned = model_id.rsplit('/').next().unwrap_or(model_id).trim();
    if cleaned.is_empty() {
        return model_id.to_owned();
    }
    cleaned
        .split('-')
        .filter(|s| !s.is_empty())
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "gpt" => "GPT".to_owned(),
            "claude" => "Claude".to_owned(),
            "gemini" => "Gemini".to_owned(),
            "pro" => "Pro".to_owned(),
            "flash" => "Flash".to_owned(),
            "mini" => "mini".to_owned(),
            "nano" => "nano".to_owned(),
            "codex" => "Codex".to_owned(),
            "sonnet" => "Sonnet".to_owned(),
            "opus" => "Opus".to_owned(),
            "haiku" => "Haiku".to_owned(),
            _ => {
                let mut chars = part.chars();
                match chars.next() {
                    Some(first) if first.is_ascii_lowercase() => {
                        let is_version_prefix = matches!(first, 'o' | 'v')
                            && part.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
                        if is_version_prefix {
                            part.to_owned()
                        } else {
                            let mut titled = String::with_capacity(part.len());
                            titled.push(first.to_ascii_uppercase());
                            titled.push_str(chars.as_str());
                            titled
                        }
                    }
                    _ => part.to_owned(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_relevant_openai_model(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    let allowed_prefix = ["gpt-", "o1", "o3", "o4", "chatgpt-"]
        .iter()
        .any(|p| lower.starts_with(p));
    if !allowed_prefix {
        return false;
    }
    let excluded = [
        "embedding",
        "tts",
        "whisper",
        "dall-e",
        "moderation",
        "audio",
        "realtime",
        "transcribe",
        "search-preview",
        "instruct",
        "babbage",
        "davinci",
    ];
    !excluded.iter().any(|bad| lower.contains(bad))
}

fn merge_builtin_live_models(
    preset: &ProviderPresetDescriptor,
    live_entries: Vec<(String, Option<String>, Option<u32>)>,
) -> Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)> {
    if live_entries.is_empty() {
        return None;
    }
    let mut merged = builtin_preset_models(preset);
    let mut seen: HashSet<String> = merged.iter().map(|m| m.model_id.clone()).collect();

    for (model_id, display_name_opt, ctx_opt) in live_entries {
        if model_id.trim().is_empty() || !seen.insert(model_id.clone()) {
            continue;
        }
        let lower = model_id.to_ascii_lowercase();
        let supports_reasoning = lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
            || lower.contains("thinking")
            || lower.contains("reasoner");
        merged.push(ProviderModelDescriptor {
            display_name: display_name_opt
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| derive_model_display_name(&model_id)),
            model_id,
            provider_id: preset.provider_id.clone(),
            driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
            supports_reasoning,
            context_window_tokens: ctx_opt,
            is_default: false,
            source: "live_probe".to_owned(),
        });
    }

    Some((merged, ProviderModelsSource::Hybrid))
}

pub(crate) fn parse_openai_models_json(
    preset: &ProviderPresetDescriptor,
    json: &Value,
) -> Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)> {
    let data = json.get("data")?.as_array()?;
    let mut live: Vec<(String, Option<String>, Option<u32>)> = data
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|id| !id.is_empty() && is_relevant_openai_model(id))
        .map(|id| (id.to_owned(), None, None))
        .collect();
    live.sort_by(|a, b| a.0.cmp(&b.0));
    merge_builtin_live_models(preset, live)
}

pub(crate) fn parse_anthropic_models_json(
    preset: &ProviderPresetDescriptor,
    json: &Value,
) -> Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)> {
    let data = json.get("data")?.as_array()?;
    let live: Vec<(String, Option<String>, Option<u32>)> = data
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let display = item
                .get("display_name")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned());
            Some((id.to_owned(), display, None))
        })
        .collect();
    merge_builtin_live_models(preset, live)
}

pub(crate) fn parse_gemini_models_json(
    preset: &ProviderPresetDescriptor,
    json: &Value,
) -> Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)> {
    let models = json.get("models")?.as_array()?;
    let live: Vec<(String, Option<String>, Option<u32>)> = models
        .iter()
        .filter_map(|item| {
            let methods = item.get("supportedGenerationMethods")?.as_array()?;
            let supports_gen = methods
                .iter()
                .any(|m| m.as_str() == Some("generateContent"));
            if !supports_gen {
                return None;
            }
            let raw_name = item.get("name")?.as_str()?.trim();
            let id = raw_name.strip_prefix("models/").unwrap_or(raw_name).trim();
            if id.is_empty() {
                return None;
            }
            let lower = id.to_ascii_lowercase();
            if ["embedding", "aqa", "imagen", "veo"]
                .iter()
                .any(|bad| lower.contains(bad))
            {
                return None;
            }
            let display = item
                .get("displayName")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned());
            let ctx = item
                .get("inputTokenLimit")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            Some((id.to_owned(), display, ctx))
        })
        .collect();
    merge_builtin_live_models(preset, live)
}

pub(crate) fn parse_openrouter_models_json(
    preset: &ProviderPresetDescriptor,
    json: &Value,
) -> Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)> {
    let data = json.get("data")?.as_array()?;
    let preset_ids: HashSet<&str> = preset.models.iter().map(|m| m.model_id.as_str()).collect();

    let mut priority_entries = Vec::new();
    let mut other_entries = Vec::new();
    for item in data {
        let Some(id) = item.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let display = item
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned());
        let ctx = item
            .get("context_length")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let entry = (id.to_owned(), display, ctx);
        if preset_ids.contains(id) {
            priority_entries.push(entry);
        } else {
            other_entries.push(entry);
        }
    }

    priority_entries.extend(other_entries);
    priority_entries.truncate(MAX_OPENROUTER_LIVE_MODELS);
    merge_builtin_live_models(preset, priority_entries)
}

pub(crate) fn parse_openai_compatible_models_json(
    preset: &ProviderPresetDescriptor,
    json: &Value,
) -> Option<(Vec<ProviderModelDescriptor>, ProviderModelsSource)> {
    let data = json.get("data")?.as_array()?;
    let mut seen = HashSet::new();
    let mut live_models = Vec::new();
    for item in data {
        let Some(id) = item.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if id.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        let is_default = live_models.is_empty();
        live_models.push(ProviderModelDescriptor {
            model_id: id.to_owned(),
            display_name: id.to_owned(),
            provider_id: preset.provider_id.clone(),
            driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
            supports_reasoning: false,
            context_window_tokens: None,
            is_default,
            source: "live_probe".to_owned(),
        });
    }
    if live_models.is_empty() {
        None
    } else {
        Some((live_models, ProviderModelsSource::Live))
    }
}

fn is_iso_timestamp_like(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() >= 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn is_valid_cli_model_id(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.len() < 2 || bytes.len() > 128 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    // 末尾が `:` や `.` のラベル・文末トークンを除外
    if matches!(bytes[bytes.len() - 1], b':' | b'.') {
        return false;
    }
    // URL・ローカルパス・純粋数値・SemVer・ISO 日時を除外
    if token.contains("://")
        || has_windows_drive_prefix(token)
        || looks_like_local_path(token)
        || bytes.iter().all(u8::is_ascii_digit)
        || parse_semver(token).is_some()
        || is_iso_timestamp_like(token)
    {
        return false;
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        return false;
    }
    // 一般的な英語単語（"Fetching", "Available" 等）を誤検知しないよう、
    // 区切り記号または数字を 1 文字以上含む識別子に限定する。
    bytes
        .iter()
        .any(|&b| b.is_ascii_digit() || matches!(b, b'-' | b'/' | b'.' | b':'))
}

fn is_prose_continuation(rest_after_token: &str) -> bool {
    // タブ区切り・複数スペース区切りの表形式は説明付きモデル行として許可する。
    if rest_after_token.starts_with('\t') || rest_after_token.starts_with("  ") {
        return false;
    }
    let trimmed = rest_after_token.trim_start();
    if trimmed.is_empty()
        || trimmed.starts_with('(')
        || trimmed.starts_with('[')
        || trimmed.starts_with('|')
        || trimmed.starts_with('-')
        || trimmed.starts_with('—')
    {
        return false;
    }
    // 単一スペースの後に通常の散文（動詞・前置詞など）が続く行はログ・注意文として除外する。
    true
}

/// 外部 CLI のモデル一覧出力（`stdout` のみ、例: `agy models`, `opencode models`）から有効なモデル ID を抽出する。
pub(crate) fn parse_cli_models_output(output: &str) -> Vec<String> {
    let cleaned = strip_ansi_escape_codes(output);
    let mut seen = HashSet::new();
    let mut results = Vec::new();

    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if [
            "fetching",
            "available",
            "loading",
            "error:",
            "warning:",
            "deprecationwarning:",
            "note:",
            "tip:",
            "info:",
            "provider:",
            "default:",
            "usage:",
            "models:",
            "---",
            "===",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        {
            continue;
        }

        let (is_bullet, effective_line) = if let Some(rest) = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("• "))
        {
            (true, rest.trim_start())
        } else {
            (false, line)
        };

        let Some(candidate) = effective_line.split_whitespace().next() else {
            continue;
        };
        if !is_valid_cli_model_id(candidate) {
            continue;
        }
        let rest = &effective_line[candidate.len()..];
        if !is_bullet && !rest.is_empty() && is_prose_continuation(rest) {
            continue;
        }
        if seen.insert(candidate.to_owned()) {
            results.push(candidate.to_owned());
        }
    }

    results
}

/// モデル ID 末尾の推論レベル接尾辞（`-low`/`-medium`/`-high`/`-xhigh` 等）を分離する。
/// ベース側が有効な CLI モデル ID として成立する場合のみ `Some((base, suffix))` を返す。
fn split_cli_effort_suffix(id: &str) -> Option<(&str, &str)> {
    let (base, suffix) = id.rsplit_once('-')?;
    let is_effort_suffix = matches!(
        suffix.to_ascii_lowercase().as_str(),
        "minimal" | "low" | "medium" | "med" | "high" | "xhigh" | "extra" | "max"
    );
    if is_effort_suffix && is_valid_cli_model_id(base) {
        Some((base, suffix))
    } else {
        None
    }
}

fn should_collapse_effort_variant(
    base_lower: &str,
    suffix_lower: &str,
    bare_bases: &HashSet<String>,
    variants_by_base: &HashMap<String, HashSet<String>>,
) -> bool {
    if variants_by_base
        .get(base_lower)
        .is_some_and(|tiers| tiers.len() >= 2)
    {
        return true;
    }
    if matches!(suffix_lower, "xhigh" | "minimal") {
        return true;
    }
    // `-max` は `gpt-5.1-codex` と `gpt-5.1-codex-max` のような別モデル名としても使われるため、
    // 裸ベース共存のみでは集約せず複数 tier 共存時に限定する。
    suffix_lower != "max" && bare_bases.contains(base_lower)
}

/// 外部 CLI プローブ出力に展開された推論レベル接尾辞付きバリアント（`*-low`/`*-medium`/`*-high`/`*-xhigh` 等）を
/// ベースモデル 1 件へ集約し、`(model_id, supports_reasoning)` の一覧（出現順保持・重複排除）を返す。
pub(crate) fn collapse_cli_effort_model_variants(
    ids: Vec<String>,
    existing_base_ids: &HashSet<String>,
) -> Vec<(String, bool)> {
    let mut bare_bases: HashSet<String> = existing_base_ids
        .iter()
        .map(|id| id.to_ascii_lowercase())
        .collect();
    let mut variants_by_base: HashMap<String, HashSet<String>> = HashMap::new();

    for id in &ids {
        if let Some((base, suffix)) = split_cli_effort_suffix(id) {
            variants_by_base
                .entry(base.to_ascii_lowercase())
                .or_default()
                .insert(suffix.to_ascii_lowercase());
        } else {
            bare_bases.insert(id.to_ascii_lowercase());
        }
    }

    // 非集約の接尾辞付きモデル（例: 単独の `qwen3-max`）自体も、`qwen3-max-high` 等のベースとして機能できるようにする。
    for id in &ids {
        if let Some((base, suffix)) = split_cli_effort_suffix(id) {
            let base_lower = base.to_ascii_lowercase();
            let suffix_lower = suffix.to_ascii_lowercase();
            if !should_collapse_effort_variant(
                &base_lower,
                &suffix_lower,
                &bare_bases,
                &variants_by_base,
            ) {
                bare_bases.insert(id.to_ascii_lowercase());
            }
        }
    }

    // 実際に集約されたベース集合を記録し、非集約 `-max` 兄弟だけで裸モデルが誤って supports_reasoning=true にならないようにする。
    let mut collapsed_bases: HashSet<String> = HashSet::new();
    for id in &ids {
        if let Some((base, suffix)) = split_cli_effort_suffix(id) {
            let base_lower = base.to_ascii_lowercase();
            let suffix_lower = suffix.to_ascii_lowercase();
            if should_collapse_effort_variant(
                &base_lower,
                &suffix_lower,
                &bare_bases,
                &variants_by_base,
            ) {
                collapsed_bases.insert(base_lower);
            }
        }
    }

    let mut collapsed: Vec<(String, bool)> = Vec::new();
    let mut index_by_lower: HashMap<String, usize> = HashMap::new();

    for id in ids {
        let (canonical_id, supports_reasoning) =
            if let Some((base, suffix)) = split_cli_effort_suffix(&id) {
                let base_lower = base.to_ascii_lowercase();
                let suffix_lower = suffix.to_ascii_lowercase();
                if should_collapse_effort_variant(
                    &base_lower,
                    &suffix_lower,
                    &bare_bases,
                    &variants_by_base,
                ) {
                    (base.to_owned(), true)
                } else {
                    let id_lower = id.to_ascii_lowercase();
                    let has_collapsed_children = collapsed_bases.contains(&id_lower);
                    (id, has_collapsed_children)
                }
            } else {
                let id_lower = id.to_ascii_lowercase();
                let has_collapsed_children = collapsed_bases.contains(&id_lower);
                (id, has_collapsed_children)
            };

        let key = canonical_id.to_ascii_lowercase();
        if let Some(&idx) = index_by_lower.get(&key) {
            if supports_reasoning {
                collapsed[idx].1 = true;
            }
        } else {
            let idx = collapsed.len();
            index_by_lower.insert(key, idx);
            collapsed.push((canonical_id, supports_reasoning));
        }
    }

    collapsed
}

/// 実行時観測モデル一覧に対しても推論レベル接尾辞の集約を適用し、メタデータ（既定フラグ・コンテキスト上限・取得元）を保持する。
fn collapse_observed_driver_models(
    preset_id: &str,
    observed: Vec<ProviderModelDescriptor>,
    existing_base_ids: &HashSet<String>,
) -> Vec<ProviderModelDescriptor> {
    struct MergedObservedMeta {
        exact: Option<ProviderModelDescriptor>,
        is_default: bool,
        context_window_tokens: Option<u32>,
        source: Option<String>,
    }

    let default_source = observed
        .first()
        .map(|m| m.source.clone())
        .unwrap_or_else(|| "live_session".to_owned());
    let observed_ids: Vec<String> = observed.iter().map(|m| m.model_id.clone()).collect();
    let collapsed = collapse_cli_effort_model_variants(observed_ids, existing_base_ids);
    let collapsed_keys: HashSet<String> = collapsed
        .iter()
        .map(|(id, _)| id.to_ascii_lowercase())
        .collect();

    let mut meta_by_key: HashMap<String, MergedObservedMeta> = HashMap::new();
    for item in observed {
        let lower = item.model_id.to_ascii_lowercase();
        let target_key = if collapsed_keys.contains(&lower) {
            Some((lower, true))
        } else if let Some((base, _)) = split_cli_effort_suffix(&item.model_id) {
            let base_lower = base.to_ascii_lowercase();
            collapsed_keys
                .contains(&base_lower)
                .then_some((base_lower, false))
        } else {
            None
        };
        let Some((key, is_exact)) = target_key else {
            continue;
        };
        let entry = meta_by_key
            .entry(key)
            .or_insert_with(|| MergedObservedMeta {
                exact: None,
                is_default: false,
                context_window_tokens: None,
                source: None,
            });
        entry.is_default |= item.is_default;
        if entry.context_window_tokens.is_none() {
            entry.context_window_tokens = item.context_window_tokens;
        }
        if entry.source.is_none() {
            entry.source = Some(item.source.clone());
        }
        if is_exact && entry.exact.is_none() {
            entry.exact = Some(item);
        }
    }

    collapsed
        .into_iter()
        .map(|(id, supports_reasoning)| {
            let key = id.to_ascii_lowercase();
            if let Some(meta) = meta_by_key.remove(&key) {
                if let Some(mut existing) = meta.exact {
                    existing.supports_reasoning |= supports_reasoning;
                    existing.is_default |= meta.is_default;
                    if existing.context_window_tokens.is_none() {
                        existing.context_window_tokens = meta.context_window_tokens;
                    }
                    existing
                } else {
                    ProviderModelDescriptor {
                        display_name: derive_model_display_name(&id),
                        model_id: id,
                        provider_id: preset_id.to_owned(),
                        driver_id: preset_id.to_owned(),
                        supports_reasoning,
                        context_window_tokens: meta.context_window_tokens,
                        is_default: meta.is_default,
                        source: meta.source.unwrap_or_else(|| default_source.clone()),
                    }
                }
            } else {
                ProviderModelDescriptor {
                    display_name: derive_model_display_name(&id),
                    model_id: id,
                    provider_id: preset_id.to_owned(),
                    driver_id: preset_id.to_owned(),
                    supports_reasoning,
                    context_window_tokens: None,
                    is_default: false,
                    source: default_source.clone(),
                }
            }
        })
        .collect()
}

async fn resolve_external_agent_models(
    preset: &ExternalAgentPreset,
    resolved_binary: Option<&str>,
    home_dir_override: Option<&str>,
    runtime: &ProbeRuntime,
    now_ms: u64,
) -> (Vec<ProviderModelDescriptor>, ProviderModelsSource) {
    let mut models: Vec<ProviderModelDescriptor> = preset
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
        .collect();
    let had_presets = !models.is_empty();
    let mut has_live = false;

    if let (Some(args), Some(bin)) = (preset.models_args.as_ref(), resolved_binary)
        && is_valid_update_args(args)
    {
        let existing_base_ids: HashSet<String> = models
            .iter()
            .map(|m| m.model_id.to_ascii_lowercase())
            .collect();
        let mut sorted_bases: Vec<&str> = existing_base_ids.iter().map(String::as_str).collect();
        sorted_bases.sort_unstable();
        let fingerprint = format!(
            "{bin}|{}|bases:{}|gen:{}",
            home_dir_override.unwrap_or(""),
            sorted_bases.join(","),
            runtime.start_gen
        );
        let cached = if runtime.bypass_aux_cache {
            None
        } else {
            let guard = runtime.live_models_cache.read().await;
            guard.get(&preset.id).and_then(|entry| {
                if entry.fingerprint == fingerprint
                    && now_ms.saturating_sub(entry.fetched_at_ms) < LIVE_MODELS_CACHE_TTL_MS
                {
                    Some(entry.models.clone())
                } else {
                    None
                }
            })
        };

        let cli_discovered = if let Some(cached_models) = cached {
            cached_models
        } else {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            // モデル一覧プローブは stderr の警告・ログ混入を防ぐため stdout のみ解析する。
            let probed = match run_cli_probe_split_streams(
                bin,
                &arg_refs,
                preset.home_dir_env.as_deref(),
                home_dir_override,
                CLI_MODELS_PROBE_TIMEOUT,
                MAX_PROBE_OUTPUT_BYTES,
            )
            .await
            {
                Some((true, stdout_only, _stderr)) => {
                    let ids = parse_cli_models_output(&stdout_only);
                    collapse_cli_effort_model_variants(ids, &existing_base_ids)
                        .into_iter()
                        .map(|(id, supports_reasoning)| ProviderModelDescriptor {
                            display_name: derive_model_display_name(&id),
                            model_id: id,
                            provider_id: preset.id.clone(),
                            driver_id: preset.id.clone(),
                            supports_reasoning,
                            context_window_tokens: None,
                            is_default: false,
                            source: "live_probe".to_owned(),
                        })
                        .collect::<Vec<_>>()
                }
                _ => Vec::new(),
            };
            if !probed.is_empty() {
                let _ = store_live_models_if_generation_matches(
                    &runtime.live_models_cache,
                    &runtime.cache_generation,
                    runtime.start_gen,
                    &preset.id,
                    CachedLiveModels {
                        models: probed.clone(),
                        source: if had_presets {
                            ProviderModelsSource::Hybrid
                        } else {
                            ProviderModelsSource::Live
                        },
                        fetched_at_ms: now_ms,
                        fingerprint,
                    },
                )
                .await;
            }
            probed
        };

        if !cli_discovered.is_empty() {
            has_live = true;
            let mut index_by_lower: HashMap<String, usize> = models
                .iter()
                .enumerate()
                .map(|(idx, m)| (m.model_id.to_ascii_lowercase(), idx))
                .collect();
            for item in cli_discovered {
                let key = item.model_id.to_ascii_lowercase();
                if let Some(&idx) = index_by_lower.get(&key) {
                    if item.supports_reasoning {
                        models[idx].supports_reasoning = true;
                    }
                } else {
                    let idx = models.len();
                    index_by_lower.insert(key, idx);
                    models.push(item);
                }
            }
        }
    }

    let observed = {
        let guard = runtime.observed_driver_models.read().await;
        guard.get(&preset.id).cloned().unwrap_or_default()
    };
    if !observed.is_empty() {
        has_live = true;
        let existing_base_ids: HashSet<String> = models
            .iter()
            .map(|m| m.model_id.to_ascii_lowercase())
            .collect();
        let collapsed_observed =
            collapse_observed_driver_models(&preset.id, observed, &existing_base_ids);
        let mut index_by_lower: HashMap<String, usize> = models
            .iter()
            .enumerate()
            .map(|(idx, m)| (m.model_id.to_ascii_lowercase(), idx))
            .collect();
        for item in collapsed_observed {
            let key = item.model_id.to_ascii_lowercase();
            if let Some(&idx) = index_by_lower.get(&key) {
                if item.supports_reasoning {
                    models[idx].supports_reasoning = true;
                }
            } else {
                let idx = models.len();
                index_by_lower.insert(key, idx);
                models.push(item);
            }
        }
    }

    if !models.is_empty() && !models.iter().any(|m| m.is_default) {
        models[0].is_default = true;
    }

    let source = match (has_live, had_presets) {
        (true, true) => ProviderModelsSource::Hybrid,
        (true, false) => ProviderModelsSource::Live,
        (false, _) => ProviderModelsSource::Preset,
    };
    (models, source)
}

// -----------------------------------------------------------------------------
// 外部 CLI のローカル設定・モデルカタログからの既定モデル／推論レベル検出（読み取り専用）
// -----------------------------------------------------------------------------

const MAX_CLI_CATALOG_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CLI_CONFIG_FILE_BYTES: u64 = 512 * 1024;
const MAX_CLI_CATALOG_FILES: usize = 16;
const MAX_CLI_CATALOG_DIR_ENTRIES: usize = 256;

/// CLI のローカル設定・キャッシュから検出した既定値とモデルカタログ。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CliLocalDefaults {
    model_id: Option<String>,
    reasoning_effort: Option<String>,
    models: Vec<ProviderModelDescriptor>,
    // モデル ID ごとのカタログ既定推論レベル（正規化済み）。
    model_efforts: HashMap<String, String>,
}

/// CLI 設定の推論レベル表記を `"low" | "medium" | "high" | "extra"` へ正規化する。
pub(crate) fn normalize_cli_reasoning_effort(raw: &str) -> Option<String> {
    let level = match raw.trim().to_ascii_lowercase().as_str() {
        "low" | "minimal" => "low",
        "medium" | "med" | "standard" | "normal" => "medium",
        "high" => "high",
        "extra" | "xhigh" | "max" | "very_high" => "extra",
        _ => return None,
    };
    Some(level.to_owned())
}

/// シンボリックリンク・非通常ファイル・上限超過を拒否してローカル設定ファイルを読み取る。
fn read_local_config_bytes(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    Some(bytes)
}

fn read_local_config_json(path: &Path, max_bytes: u64) -> Option<Value> {
    serde_json::from_slice(&read_local_config_bytes(path, max_bytes)?).ok()
}

fn json_str<'a>(val: &'a Value, key: &str) -> Option<&'a str> {
    val.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn sanitize_cli_model_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    is_valid_cli_model_id(trimmed).then(|| trimmed.to_owned())
}

fn cli_catalog_model(
    preset: &ExternalAgentPreset,
    model_id: String,
    display_name: String,
) -> ProviderModelDescriptor {
    ProviderModelDescriptor {
        model_id,
        display_name,
        provider_id: preset.id.clone(),
        driver_id: preset.id.clone(),
        supports_reasoning: true,
        context_window_tokens: None,
        is_default: false,
        source: "live_probe".to_owned(),
    }
}

fn is_claude_cli_preset(preset: &ExternalAgentPreset) -> bool {
    preset.protocol == nexum_core::presets::DriverProtocol::ClaudeCli || preset.id == "claude-cli"
}

fn is_codex_cli_preset(preset: &ExternalAgentPreset) -> bool {
    preset.protocol == nexum_core::presets::DriverProtocol::CodexAppServer
        || preset.id == "acp:codex"
        || preset.home_dir_env.as_deref() == Some("CODEX_HOME")
}

/// プリセット種別に応じて CLI のローカル設定・モデルカタログを読み取る（秘密情報ファイルは読まない）。
fn discover_cli_local_defaults(
    preset: &ExternalAgentPreset,
    home_dir_override: Option<&str>,
) -> CliLocalDefaults {
    let Some(home) = resolve_agent_home_dir(
        home_dir_override,
        preset.home_dir_env.as_deref(),
        preset.default_home_dir.as_deref(),
    ) else {
        return CliLocalDefaults::default();
    };
    if is_claude_cli_preset(preset) {
        discover_claude_cli_defaults(preset, &home)
    } else if is_codex_cli_preset(preset) {
        discover_codex_cli_defaults(preset, &home)
    } else {
        discover_generic_cli_defaults(&home)
    }
}

fn newest_claude_catalog(home: &Path) -> Option<Value> {
    let cache_dir = home.join("cache");
    let cache_meta = std::fs::symlink_metadata(&cache_dir).ok()?;
    if cache_meta.file_type().is_symlink() || !cache_meta.is_dir() {
        return None;
    }
    let dir = cache_dir.join("model-catalog");
    let dir_meta = std::fs::symlink_metadata(&dir).ok()?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return None;
    }
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&dir)
        .ok()?
        .take(MAX_CLI_CATALOG_DIR_ENTRIES)
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with("-cc.json"))
        .filter_map(|entry| {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return None;
            }
            Some((meta.modified().ok()?, path))
        })
        .collect();
    candidates.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    candidates
        .into_iter()
        .take(MAX_CLI_CATALOG_FILES)
        .find_map(|(_, path)| read_local_config_json(&path, MAX_CLI_CATALOG_FILE_BYTES))
}

fn discover_claude_cli_defaults(preset: &ExternalAgentPreset, home: &Path) -> CliLocalDefaults {
    let settings = read_local_config_json(&home.join("settings.json"), MAX_CLI_CONFIG_FILE_BYTES);
    let catalog_root = newest_claude_catalog(home);
    let catalog = catalog_root
        .as_ref()
        .map(|root| root.get("catalog").unwrap_or(root));
    let config = catalog.and_then(|c| c.get("config"));
    let state = catalog.and_then(|c| c.get("state"));

    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for entry in config
        .and_then(|c| c.get("models"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = json_str(entry, "id").and_then(sanitize_cli_model_id) else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        let display_name = match json_str(entry, "name") {
            Some(name)
                if id.starts_with("claude-")
                    && !name.to_ascii_lowercase().starts_with("claude") =>
            {
                format!("Claude {name}")
            }
            Some(name) => name.to_owned(),
            None => id.clone(),
        };
        models.push(cli_catalog_model(preset, id, display_name));
    }

    let resolve_model = |raw: &str| {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        let (base, ctx_suffix) = if lower.ends_with("[1m]") {
            (&trimmed[..trimmed.len() - 4], Some("[1m]"))
        } else if lower.ends_with("[2m]") {
            (&trimmed[..trimmed.len() - 4], Some("[2m]"))
        } else {
            (trimmed, None)
        };
        let alias_target = config
            .and_then(|c| c.get("provider_alias_targets"))
            .and_then(|targets| targets.get(base.to_ascii_lowercase()))
            .and_then(|target| json_str(target, "default"));
        let resolved = sanitize_cli_model_id(alias_target.unwrap_or(base))?;
        Some(match ctx_suffix {
            Some(suffix) => format!("{resolved}{suffix}"),
            None => resolved,
        })
    };
    let model_id = settings
        .as_ref()
        .and_then(|s| json_str(s, "model"))
        .and_then(resolve_model)
        .or_else(|| {
            state
                .and_then(|s| json_str(s, "model"))
                .and_then(resolve_model)
        });

    let reasoning_effort = settings
        .as_ref()
        .and_then(|s| json_str(s, "effortLevel").or_else(|| json_str(s, "effort")))
        .or_else(|| {
            state
                .and_then(|s| s.get("thinking"))
                .and_then(|t| json_str(t, "effort"))
        })
        .and_then(normalize_cli_reasoning_effort);

    CliLocalDefaults {
        model_id,
        reasoning_effort,
        models,
        model_efforts: HashMap::new(),
    }
}

/// TOML の最初のテーブル見出しより前にあるトップレベル文字列キーだけを取り出す。
fn parse_toml_top_level_string(content: &str, key: &str) -> Option<String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            break;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        if lhs.trim() != key {
            continue;
        }
        let rhs = rhs.trim();
        let parsed = if let Some(inner) = rhs.strip_prefix("\"\"\"") {
            let end = inner.find("\"\"\"")?;
            inner[..end].to_owned()
        } else if let Some(inner) = rhs.strip_prefix("'''") {
            let end = inner.find("'''")?;
            inner[..end].to_owned()
        } else if let Some(inner) = rhs.strip_prefix('\'') {
            let end = inner.find('\'')?;
            inner[..end].to_owned()
        } else {
            let inner = rhs.strip_prefix('"')?;
            let mut out = String::new();
            let mut chars = inner.chars();
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    match chars.next()? {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        't' => out.push('\t'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        other => out.push(other),
                    }
                } else if ch == '"' {
                    closed = true;
                    break;
                } else {
                    out.push(ch);
                }
            }
            if !closed {
                return None;
            }
            out
        };
        let value = parsed.trim();
        return (!value.is_empty()).then(|| value.to_owned());
    }
    None
}

fn discover_codex_cli_defaults(preset: &ExternalAgentPreset, home: &Path) -> CliLocalDefaults {
    let config = read_local_config_bytes(&home.join("config.toml"), MAX_CLI_CONFIG_FILE_BYTES)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let model_id =
        parse_toml_top_level_string(&config, "model").and_then(|m| sanitize_cli_model_id(&m));
    let reasoning_effort = parse_toml_top_level_string(&config, "model_reasoning_effort")
        .and_then(|e| normalize_cli_reasoning_effort(&e));

    let cache = read_local_config_json(&home.join("models_cache.json"), MAX_CLI_CATALOG_FILE_BYTES);
    let mut models = Vec::new();
    let mut model_efforts = HashMap::new();
    let mut seen = HashSet::new();
    for entry in cache
        .as_ref()
        .and_then(|c| c.get("models"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(slug) = json_str(entry, "slug").and_then(sanitize_cli_model_id) else {
            continue;
        };
        let hidden = json_str(entry, "visibility") == Some("hide");
        if (hidden && model_id.as_deref() != Some(slug.as_str())) || !seen.insert(slug.clone()) {
            continue;
        }
        let default_level = json_str(entry, "default_reasoning_level");
        let has_levels = entry
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .is_some_and(|levels| !levels.is_empty());
        if let Some(level) = default_level.and_then(normalize_cli_reasoning_effort) {
            model_efforts.insert(slug.clone(), level);
        }
        let display_name =
            json_str(entry, "display_name").map_or_else(|| slug.clone(), str::to_owned);
        let mut model = cli_catalog_model(preset, slug, display_name);
        model.supports_reasoning = default_level.is_some() || has_levels;
        model.context_window_tokens = entry
            .get("context_window")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        models.push(model);
    }

    CliLocalDefaults {
        model_id,
        reasoning_effort,
        models,
        model_efforts,
    }
}

fn discover_generic_cli_defaults(home: &Path) -> CliLocalDefaults {
    for name in ["settings.json", "opencode.json", "config.json"] {
        let Some(json) = read_local_config_json(&home.join(name), MAX_CLI_CONFIG_FILE_BYTES) else {
            continue;
        };
        let model_id = json_str(&json, "model")
            .or_else(|| json.get("model").and_then(|m| json_str(m, "name")))
            .and_then(sanitize_cli_model_id);
        let reasoning_effort = json_str(&json, "reasoning_effort")
            .or_else(|| json_str(&json, "effortLevel"))
            .and_then(normalize_cli_reasoning_effort);
        if model_id.is_none() && reasoning_effort.is_none() {
            continue;
        }
        return CliLocalDefaults {
            model_id,
            reasoning_effort,
            ..CliLocalDefaults::default()
        };
    }
    CliLocalDefaults::default()
}

/// 検出カタログをモデル一覧の先頭へ統合し、既定モデル・既定推論レベルを確定する。
fn apply_cli_local_defaults(
    preset: &ExternalAgentPreset,
    models: &mut Vec<ProviderModelDescriptor>,
    source: &mut ProviderModelsSource,
    defaults: CliLocalDefaults,
) -> (Option<String>, Option<String>) {
    let CliLocalDefaults {
        mut model_id,
        mut reasoning_effort,
        models: mut discovered,
        model_efforts,
    } = defaults;

    let had_existing = !models.is_empty();
    let mut added_live = false;

    if !discovered.is_empty() {
        added_live = true;
        let existing_windows: HashMap<String, u32> = models
            .iter()
            .filter_map(|m| m.context_window_tokens.map(|w| (m.model_id.clone(), w)))
            .collect();
        for item in &mut discovered {
            if item.context_window_tokens.is_none() {
                item.context_window_tokens = existing_windows.get(&item.model_id).copied();
            }
        }
        let ids: HashSet<String> = discovered.iter().map(|m| m.model_id.clone()).collect();
        let rest = std::mem::take(models)
            .into_iter()
            .filter(|m| !ids.contains(&m.model_id));
        *models = discovered.into_iter().chain(rest).collect();
    }

    // ローカル設定の既定モデル ID を既存モデルと大小文字無視で照合し、
    // 集約済みの推論レベル接尾辞付きバリアント（例: `foo-high`）なら推論対応ベースモデル `foo` へ正規化する。
    if let Some(id) = model_id.as_deref() {
        if let Some(existing_id) = models
            .iter()
            .find(|m| m.model_id.eq_ignore_ascii_case(id))
            .map(|m| m.model_id.clone())
        {
            model_id = Some(existing_id);
        } else if let Some((base, suffix)) = split_cli_effort_suffix(id)
            && let Some(matched_id) = models
                .iter()
                .find(|m| m.supports_reasoning && m.model_id.eq_ignore_ascii_case(base))
                .map(|m| m.model_id.clone())
        {
            let inferred_effort = if reasoning_effort.is_none() {
                normalize_cli_reasoning_effort(suffix)
            } else {
                None
            };
            model_id = Some(matched_id);
            if inferred_effort.is_some() {
                reasoning_effort = inferred_effort;
            }
        }
    }

    if let Some(id) = model_id.as_deref() {
        if !models.iter().any(|m| m.model_id.eq_ignore_ascii_case(id)) {
            models.insert(0, cli_catalog_model(preset, id.to_owned(), id.to_owned()));
            added_live = true;
        }
        for model in models.iter_mut() {
            model.is_default = model.model_id.eq_ignore_ascii_case(id);
        }
    } else if !models.is_empty() {
        let default_idx = models.iter().position(|m| m.is_default).unwrap_or(0);
        for (idx, model) in models.iter_mut().enumerate() {
            model.is_default = idx == default_idx;
        }
    }

    if added_live {
        *source = match *source {
            ProviderModelsSource::Preset if !had_existing => ProviderModelsSource::Live,
            ProviderModelsSource::Preset => ProviderModelsSource::Hybrid,
            other => other,
        };
    }

    let default_model_id = model_id.or_else(|| fallback_default_model_id(models));
    let default_reasoning_effort = reasoning_effort.or_else(|| {
        default_model_id
            .as_ref()
            .and_then(|id| model_efforts.get(id).cloned())
    });
    (default_model_id, default_reasoning_effort)
}

fn fallback_default_model_id(models: &[ProviderModelDescriptor]) -> Option<String> {
    models
        .iter()
        .find(|m| m.is_default)
        .or_else(|| models.first())
        .map(|m| m.model_id.clone())
}

/// 許可リスト方式で解決された CLI 更新コマンド計画（シェル補間一切なし）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CliUpdatePlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub command_display: String,
    pub apply_home_dir_env: bool,
}

/// 外部 CLI プリセットと解決済みバイナリから安全な CLI 更新計画を構築する。
pub(crate) fn resolve_cli_update_plan(
    preset: &ExternalAgentPreset,
    resolved_primary: Option<&Path>,
    version_fallback_installed: bool,
    resolved_npm: Option<&Path>,
) -> Option<CliUpdatePlan> {
    if let (Some(update_args), Some(primary_bin)) = (preset.update_args.as_ref(), resolved_primary)
        && is_valid_update_args(update_args)
    {
        return Some(CliUpdatePlan {
            program: primary_bin.to_path_buf(),
            args: update_args.clone(),
            command_display: format!("{} {}", preset.command, update_args.join(" ")),
            apply_home_dir_env: true,
        });
    }

    if let (Some(npm_pkg), Some(npm_bin)) = (preset.npm_package.as_deref(), resolved_npm)
        && (resolved_primary.is_some() || version_fallback_installed)
        && is_valid_npm_package_name(npm_pkg)
    {
        let pkg_spec = format!("{npm_pkg}@latest");
        return Some(CliUpdatePlan {
            program: npm_bin.to_path_buf(),
            args: vec!["install".to_owned(), "-g".to_owned(), pkg_spec.clone()],
            command_display: format!("npm install -g {pkg_spec}"),
            apply_home_dir_env: false,
        });
    }

    None
}

async fn execute_cli_update_command(
    plan: &CliUpdatePlan,
    home_dir_env: Option<&str>,
    home_dir_override: Option<&str>,
) -> (bool, String) {
    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    sanitize_plan_cli_env(&mut cmd);
    if plan.apply_home_dir_env
        && apply_home_dir_env(&mut cmd, home_dir_env, home_dir_override).is_err()
    {
        return (false, "invalid home_dir override".to_owned());
    }

    let Ok(mut child) = cmd.spawn() else {
        return (false, "failed to spawn CLI update process".to_owned());
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let mut out_task = tokio::spawn(async move {
        match stdout {
            Some(s) => drain_stream_bounded(s, MAX_CLI_UPDATE_OUTPUT_BYTES).await,
            None => Vec::new(),
        }
    });
    let mut err_task = tokio::spawn(async move {
        match stderr {
            Some(s) => drain_stream_bounded(s, MAX_CLI_UPDATE_OUTPUT_BYTES).await,
            None => Vec::new(),
        }
    });

    let status = match tokio::time::timeout(CLI_UPDATE_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(_)) => {
            out_task.abort();
            err_task.abort();
            return (false, "CLI update process failed".to_owned());
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return (false, "CLI update timed out after 120 seconds".to_owned());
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
    if combined.len() > MAX_CLI_UPDATE_OUTPUT_BYTES {
        let mut end = MAX_CLI_UPDATE_OUTPUT_BYTES;
        while end > 0 && !combined.is_char_boundary(end) {
            end -= 1;
        }
        combined.truncate(end);
    }

    (status.success(), combined)
}

fn strip_ansi_escape_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if !c.is_control() || matches!(c, '\n' | '\r' | '\t') {
            out.push(c);
        }
    }
    out
}

fn redact_url_userinfo(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if let Some(rel) = input[i..].find("://") {
            let scheme_end = i + rel + 3;
            out.push_str(&input[i..scheme_end]);
            let rest = &input[scheme_end..];
            let span_len = rest
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '/' | '"' | '\'' | ')' | ']' | '}' | '>' | ',' | ';')
                })
                .unwrap_or(rest.len());
            let authority = &rest[..span_len];
            if let Some(at_pos) = authority.rfind('@') {
                out.push_str("[redacted]@");
                out.push_str(&authority[at_pos + 1..]);
            } else {
                out.push_str(authority);
            }
            i = scheme_end + span_len;
        } else {
            out.push_str(&input[i..]);
            break;
        }
    }
    out
}

fn is_path_delimiter(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '}' | '>' | ',' | ';')
}

fn is_preceded_by_boundary(s: &str, idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    s[..idx]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_ascii_alphanumeric())
}

fn consume_windows_path(rest: &str, closing_quote: Option<char>) -> usize {
    if let Some(q) = closing_quote {
        return rest.find([q, '\n', '\r']).unwrap_or(rest.len());
    }
    let bytes = rest.as_bytes();
    let mut end = 0;
    while end < bytes.len() {
        let ch = rest[end..].chars().next().unwrap_or('\0');
        if matches!(
            ch,
            '"' | '\'' | ')' | ']' | '}' | '>' | ',' | ';' | '\n' | '\r'
        ) {
            break;
        }
        if ch.is_whitespace() {
            if ch != ' ' {
                break;
            }
            // Windows ユーザーディレクトリ等の空白（例: `C:\Users\John Doe\AppData\...`）を
            // 後続に `\` または `/` が出現する場合のみ継続消費する。
            let ahead = &rest[end + 1..];
            let delim_pos = ahead
                .find(|c: char| {
                    matches!(
                        c,
                        '"' | '\'' | ')' | ']' | '}' | '>' | ',' | ';' | '\n' | '\r'
                    )
                })
                .unwrap_or(ahead.len());
            let segment = &ahead[..delim_pos];
            if let Some(sep_pos) = segment.find(['\\', '/'])
                && segment[..sep_pos].matches(' ').count() <= 2
            {
                end += 1 + sep_pos + 1;
                continue;
            }
            break;
        }
        end += ch.len_utf8();
    }
    end
}

fn redact_local_abs_paths(input: &str) -> String {
    const UNIX_ROOTS: &[&str] = &[
        "/Users/", "/home/", "/tmp/", "/var/", "/opt/", "/usr/", "/etc/",
    ];
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &input[i..];

        // 1. file:///... URI
        if rest.len() >= 8
            && rest[..8].eq_ignore_ascii_case("file:///")
            && is_preceded_by_boundary(input, i)
        {
            let prev_quote = if i > 0 {
                input[..i]
                    .chars()
                    .next_back()
                    .filter(|c| matches!(c, '"' | '\''))
            } else {
                None
            };
            let after_scheme = &rest[8..];
            let consumed = if after_scheme.len() >= 3
                && after_scheme.as_bytes()[0].is_ascii_alphabetic()
                && after_scheme.as_bytes()[1] == b':'
                && matches!(after_scheme.as_bytes()[2], b'/' | b'\\')
            {
                8 + consume_windows_path(after_scheme, prev_quote)
            } else {
                rest.find(is_path_delimiter).unwrap_or(rest.len())
            };
            out.push_str("[PATH]");
            i += consumed;
            continue;
        }

        // 2. Windows ドライブ絶対パス（例: `C:\Users\John Doe\...`, `USERPROFILE=C:\Users\...`）
        if rest.len() >= 3
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
            && is_preceded_by_boundary(input, i)
        {
            let prev_quote = if i > 0 {
                input[..i]
                    .chars()
                    .next_back()
                    .filter(|c| matches!(c, '"' | '\''))
            } else {
                None
            };
            let consumed = consume_windows_path(rest, prev_quote);
            out.push_str("[PATH]");
            i += consumed;
            continue;
        }

        // 3. Windows UNC パス（例: `\\server\share\path`）
        if rest.len() >= 5
            && bytes[i] == b'\\'
            && bytes[i + 1] == b'\\'
            && bytes[i + 2].is_ascii_alphanumeric()
            && (i == 0 || bytes[i - 1] != b'\\')
            && is_preceded_by_boundary(input, i)
        {
            let end = rest.find(is_path_delimiter).unwrap_or(rest.len());
            if rest[2..end].contains('\\') {
                out.push_str("[PATH]");
                i += end;
                continue;
            }
        }

        // 4. Unix 絶対パス（例: `--prefix=/Users/...`, `HOME=/home/...`, `/tmp/...`）
        if bytes[i] == b'/'
            && is_preceded_by_boundary(input, i)
            && UNIX_ROOTS.iter().any(|root| rest.starts_with(root))
        {
            let end = rest.find(is_path_delimiter).unwrap_or(rest.len());
            out.push_str("[PATH]");
            i += end;
            continue;
        }

        let ch = rest.chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn consume_secret_value(rest: &str) -> usize {
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return 0;
    };
    if matches!(first, '"' | '\'') {
        let mut idx = first.len_utf8();
        for c in chars {
            idx += c.len_utf8();
            if c == first || c == '\n' || c == '\r' {
                break;
            }
        }
        return idx;
    }
    rest.find(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}' | '>')
    })
    .unwrap_or(rest.len())
}

fn redact_secrets_in_text(input: &str) -> String {
    const JSON_SECRET_KEYS: &[&str] = &[
        "authorization",
        "x-api-key",
        "x-goog-api-key",
        "access_token",
        "refresh_token",
        "auth_token",
        "api_key",
        "apikey",
        "token",
        "secret",
        "password",
    ];
    const HEADER_SECRET_KEYS: &[&str] = &["x-goog-api-key", "x-api-key"];
    const KV_SECRET_KEYS: &[&str] = &[
        ":_authtoken=",
        "access_token=",
        "refresh_token=",
        "auth_token=",
        "api_key=",
        "apikey=",
        "token=",
        "secret=",
        "password=",
    ];
    const INLINE_SECRET_PREFIXES: &[&str] = &[
        "github_pat_",
        "sk-",
        "npm_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "AIza",
        "AKIA",
        "ASIA",
    ];

    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &input[i..];

        // 1. JSON 形式の機密キー（例: `"Authorization": "Bearer secret"`, `"x-api-key": "secret"`, `"token": "abc"`）
        if matches!(bytes[i], b'"' | b'\'') {
            let quote = bytes[i] as char;
            if let Some(close_rel) = rest[1..].find(quote) {
                let key = &rest[1..1 + close_rel];
                let key_lower = key.to_ascii_lowercase();
                if JSON_SECRET_KEYS.contains(&key_lower.as_str()) {
                    let after_key = &rest[1 + close_rel + 1..];
                    let ws_before_colon = after_key.len() - after_key.trim_start().len();
                    let at_colon = &after_key[ws_before_colon..];
                    if let Some(after_colon) = at_colon.strip_prefix(':') {
                        let ws_after_colon = after_colon.len() - after_colon.trim_start().len();
                        let val_slice = &after_colon[ws_after_colon..];
                        let val_len = consume_secret_value(val_slice);
                        if val_len > 0 {
                            let prefix_len =
                                1 + close_rel + 1 + ws_before_colon + 1 + ws_after_colon;
                            out.push_str(&rest[..prefix_len]);
                            if val_slice.starts_with('"') {
                                out.push_str("\"[REDACTED]\"");
                            } else if val_slice.starts_with('\'') {
                                out.push_str("'[REDACTED]'");
                            } else {
                                out.push_str("[REDACTED]");
                            }
                            i += prefix_len + val_len;
                            continue;
                        }
                    }
                }
            }
        }

        // 2. Bearer <token>
        if rest.len() >= 7
            && rest[..6].eq_ignore_ascii_case("bearer")
            && rest.as_bytes()[6].is_ascii_whitespace()
            && is_preceded_by_boundary(input, i)
        {
            let after_bearer = &rest[6..];
            let ws_len = after_bearer.len() - after_bearer.trim_start().len();
            let val_slice = &after_bearer[ws_len..];
            let val_len = consume_secret_value(val_slice);
            if val_len > 0 {
                out.push_str(&rest[..6 + ws_len]);
                out.push_str("[REDACTED]");
                i += 6 + ws_len + val_len;
                continue;
            }
        }

        // 3. x-api-key[:= ]<token> / x-goog-api-key[:= ]<token>
        if is_preceded_by_boundary(input, i)
            && let Some(hdr) = HEADER_SECRET_KEYS.iter().find(|h| {
                rest.len() > h.len()
                    && rest[..h.len()].eq_ignore_ascii_case(h)
                    && matches!(rest.as_bytes()[h.len()], b':' | b'=' | b' ')
            })
        {
            let after_hdr = &rest[hdr.len()..];
            let sep_len = if matches!(after_hdr.as_bytes()[0], b':' | b'=') {
                1
            } else {
                0
            };
            let after_sep = &after_hdr[sep_len..];
            let ws_len = after_sep.len() - after_sep.trim_start().len();
            let val_slice = &after_sep[ws_len..];
            let val_len = consume_secret_value(val_slice);
            if val_len > 0 {
                out.push_str(&rest[..hdr.len() + sep_len + ws_len]);
                out.push_str("[REDACTED]");
                i += hdr.len() + sep_len + ws_len + val_len;
                continue;
            }
        }

        // 4. key=value 形式（例: `:_authToken=...`, `API_KEY=...`, `TOKEN=...`, `SECRET=...`）
        if let Some(kv) = KV_SECRET_KEYS.iter().find(|k| {
            rest.len() >= k.len()
                && rest[..k.len()].eq_ignore_ascii_case(k)
                && (k.starts_with(':')
                    || is_preceded_by_boundary(input, i)
                    || input[..i].ends_with('_'))
        }) {
            let val_slice = &rest[kv.len()..];
            let val_len = consume_secret_value(val_slice);
            if val_len > 0 {
                out.push_str("[REDACTED]");
                i += kv.len() + val_len;
                continue;
            }
        }

        // 5. インライン秘密プレフィックス（`sk-`, `npm_`, `ghp_`, `gho_`, `ghu_`, `ghs_`, `github_pat_`, `AIza`, `AKIA`, `ASIA`）
        if is_preceded_by_boundary(input, i)
            && let Some(pfx) = INLINE_SECRET_PREFIXES
                .iter()
                .find(|p| rest.starts_with(*p) && rest.len() > p.len())
        {
            let tok_len = rest
                .find(|c: char| {
                    !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/'))
                })
                .unwrap_or(rest.len());
            if tok_len > pfx.len() {
                out.push_str("[REDACTED]");
                i += tok_len;
                continue;
            }
        }

        let ch = rest.chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// CLI 更新コマンドの出力から ANSI 制御文字・URL 認証情報・秘密トークン・ローカル絶対パスを除去し、400 文字以内に要約する。
pub(crate) fn sanitize_cli_update_output(raw: &str) -> String {
    let stripped = strip_ansi_escape_codes(raw);
    let no_userinfo = redact_url_userinfo(&stripped);
    let no_paths = redact_local_abs_paths(&no_userinfo);
    let no_secrets = redact_secrets_in_text(&no_paths);

    let joined = no_secrets.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= MAX_CLI_UPDATE_MESSAGE_CHARS {
        return joined;
    }
    let truncated: String = joined
        .chars()
        .take(MAX_CLI_UPDATE_MESSAGE_CHARS.saturating_sub(1))
        .collect();
    format!("{truncated}…")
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
            extract_semver("gemini-cli 1.4.2-beta.1+build.99"),
            Some("v1.4.2-beta.1".to_owned())
        );
        assert_eq!(
            extract_semver("codex 0.174.0-alpha.1"),
            Some("v0.174.0-alpha.1".to_owned())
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
                    default_model_id: None,
                    default_reasoning_effort: None,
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
                    default_model_id: None,
                    default_reasoning_effort: None,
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

    #[test]
    fn parse_agy_login_status_output_handles_signed_in_unauthenticated_and_unsupported_cli() {
        let hint = "agy login";
        // 1. 正常ログイン時はメールアドレスを一切漏らさず Authenticated を返す
        let auth = parse_agy_login_status_output(
            true,
            "Signed in as alice@example.com (Google OAuth).",
            hint,
        );
        assert_eq!(
            auth,
            Some(ProviderAuthStatus::Authenticated {
                plan_label: Some("Google Account".to_owned()),
                detail: None,
            })
        );

        // 2. 未ログイン時は明示的に Unauthenticated を返す（共有ディレクトリの誤検知を防ぐ）
        assert_eq!(
            parse_agy_login_status_output(
                false,
                "Error: not signed in; run 'agy login' to sign in",
                hint,
            ),
            Some(ProviderAuthStatus::Unauthenticated {
                hint: hint.to_owned(),
            })
        );
        assert_eq!(
            parse_agy_login_status_output(false, "Error: Please sign in to continue", hint),
            Some(ProviderAuthStatus::Unauthenticated {
                hint: hint.to_owned(),
            })
        );
        for unauth_msg in [
            "Error: authentication required",
            "Error: unauthorized",
            "Error: token expired",
            "Error: credentials expired",
            "Error: no credentials found",
        ] {
            assert_eq!(
                parse_agy_login_status_output(false, unauth_msg, hint),
                Some(ProviderAuthStatus::Unauthenticated {
                    hint: hint.to_owned(),
                }),
                "must detect unauthenticated output: {unauth_msg}"
            );
        }

        // 3. 終了コード 0 でも否定文言が含まれる場合は Unauthenticated 扱い
        assert_eq!(
            parse_agy_login_status_output(true, "not signed in", hint),
            Some(ProviderAuthStatus::Unauthenticated {
                hint: hint.to_owned(),
            })
        );

        // 4. 終了コード 0 でも空出力・ヘルプ表示、または旧 CLI 等で --status 未対応の場合は
        //    None を返しディレクトリ判定へフォールバックさせる（誤陽性 Authenticated を防ぐ）
        assert_eq!(parse_agy_login_status_output(true, "", hint), None);
        assert_eq!(
            parse_agy_login_status_output(
                true,
                "Usage: agy login [flags]\n  --status  Check current authentication status",
                hint,
            ),
            None
        );
        assert_eq!(
            parse_agy_login_status_output(false, "flag provided but not defined: -status", hint),
            None
        );
        assert_eq!(parse_agy_login_status_output(false, "", hint), None);
    }

    #[test]
    fn compare_version_strings_handles_prefixes_and_prereleases() {
        use std::cmp::Ordering;
        assert_eq!(
            compare_version_strings("v0.174.0", "0.175.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_version_strings("V2.1.15", "v2.1.15"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_version_strings("2.2.0", "v2.1.99"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_version_strings("v1.4.2-beta.1", "1.4.3+build.9"),
            Some(Ordering::Less)
        );
        // SemVer 2.0.0 プレリリース優先度・2桁バージョン互換
        assert_eq!(
            compare_version_strings("0.174.0-alpha.1", "0.174.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_version_strings("v2.1.337", "v2.1.351"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_version_strings("v1.9.0", "v1.10.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_version_strings("1.0.0-alpha.2", "1.0.0-alpha.10"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_version_strings("1.0.0-rc.1", "1.0.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_version_strings("1.6", "1.6.0"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_version_strings("1.6", "1.6.1"),
            Some(Ordering::Less)
        );
        assert_eq!(compare_version_strings("invalid", "1.0.0"), None);
    }

    #[test]
    fn npm_package_and_update_args_validation_blocks_injection() {
        assert!(is_valid_npm_package_name("@openai/codex"));
        assert!(is_valid_npm_package_name("@anthropic-ai/claude-code"));
        assert!(is_valid_npm_package_name("@google/gemini-cli"));
        assert!(is_valid_npm_package_name("simple-pkg_1.0"));

        for bad_pkg in [
            "",
            "-flag",
            "@scope/../evil",
            "@scope/pkg;rm -rf /",
            "@scope/pkg && whoami",
            "UPPERCASE",
            "@scope/a/b",
            "pkg with space",
        ] {
            assert!(
                !is_valid_npm_package_name(bad_pkg),
                "expected invalid npm package: {bad_pkg}"
            );
            assert!(build_npm_registry_latest_url(bad_pkg).is_err());
        }

        let url = build_npm_registry_latest_url("@openai/codex").expect("valid npm url");
        assert_eq!(
            url.as_str(),
            "https://registry.npmjs.org/@openai/codex/latest"
        );

        assert!(is_valid_update_args(&["update".to_owned()]));
        assert!(is_valid_update_args(&[
            "self-update".to_owned(),
            "now".to_owned()
        ]));
        assert!(!is_valid_update_args(&[]));
        assert!(!is_valid_update_args(&["update;whoami".to_owned()]));
        assert!(!is_valid_update_args(&["update && id".to_owned()]));
        assert!(!is_valid_update_args(&[
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
            "e".to_owned(),
        ]));
    }

    fn sample_claude_preset() -> ExternalAgentPreset {
        ExternalAgentPreset {
            id: "claude-cli".to_owned(),
            display_name: "Claude Code CLI".to_owned(),
            protocol: nexum_core::presets::DriverProtocol::ClaudeCli,
            auth_layer: AuthLayer::PlanCli,
            command: "claude".to_owned(),
            args: Vec::new(),
            supports_native_resume: true,
            supports_fork_session: true,
            home_dir_env: Some("CLAUDE_CONFIG_DIR".to_owned()),
            default_home_dir: Some("~/.claude".to_owned()),
            login_hint: Some("claude auth login".to_owned()),
            version_fallback_command: None,
            update_args: Some(vec!["update".to_owned()]),
            npm_package: Some("@anthropic-ai/claude-code".to_owned()),
            version_npm_package: None,
            models_args: None,
            models: Vec::new(),
        }
    }

    fn sample_codex_preset() -> ExternalAgentPreset {
        ExternalAgentPreset {
            id: "acp:codex".to_owned(),
            display_name: "Codex (ACP)".to_owned(),
            protocol: nexum_core::presets::DriverProtocol::Acp,
            auth_layer: AuthLayer::PlanCli,
            command: "codex-acp".to_owned(),
            args: Vec::new(),
            supports_native_resume: true,
            supports_fork_session: false,
            home_dir_env: Some("CODEX_HOME".to_owned()),
            default_home_dir: Some("~/.codex".to_owned()),
            login_hint: Some("codex login".to_owned()),
            version_fallback_command: Some("codex".to_owned()),
            update_args: None,
            npm_package: Some("@agentclientprotocol/codex-acp".to_owned()),
            version_npm_package: Some("@openai/codex".to_owned()),
            models_args: None,
            models: Vec::new(),
        }
    }

    fn preset_model(preset: &ExternalAgentPreset, id: &str) -> ProviderModelDescriptor {
        ProviderModelDescriptor {
            model_id: id.to_owned(),
            display_name: id.to_owned(),
            provider_id: preset.id.clone(),
            driver_id: preset.id.clone(),
            supports_reasoning: false,
            context_window_tokens: None,
            is_default: false,
            source: "driver_catalog".to_owned(),
        }
    }

    #[test]
    fn normalize_cli_reasoning_effort_maps_aliases() {
        assert_eq!(
            normalize_cli_reasoning_effort(" Minimal ").as_deref(),
            Some("low")
        );
        assert_eq!(
            normalize_cli_reasoning_effort("standard").as_deref(),
            Some("medium")
        );
        assert_eq!(
            normalize_cli_reasoning_effort("HIGH").as_deref(),
            Some("high")
        );
        assert_eq!(
            normalize_cli_reasoning_effort("xhigh").as_deref(),
            Some("extra")
        );
        for ignored in ["default", "auto", "off", "", "ultra"] {
            assert_eq!(normalize_cli_reasoning_effort(ignored), None, "{ignored}");
        }
    }

    #[test]
    fn claude_cli_defaults_resolve_alias_and_merge_catalog() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        std::fs::write(
            home.join("settings.json"),
            r#"{"model":"opus","effortLevel":"medium"}"#,
        )
        .unwrap();
        let catalog_dir = home.join("cache").join("model-catalog");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(
            catalog_dir.join("first-party-cc.json"),
            r#"{"catalog":{
                "config":{
                    "models":[
                        {"id":"claude-opus-9-1","name":"Opus 9.1"},
                        {"id":"claude-sonnet-9-0","name":"Claude Sonnet 9"},
                        {"id":"claude-opus-9-1","name":"duplicate"}
                    ],
                    "provider_alias_targets":{"opus":{"default":"claude-opus-9-1"}}
                },
                "state":{"model":"claude-sonnet-9-0","thinking":{"effort":"high"}}
            }}"#,
        )
        .unwrap();
        std::fs::write(home.join(".credentials.json"), "secret-should-not-be-read").unwrap();

        let preset = sample_claude_preset();
        let home_str = home.to_string_lossy().into_owned();
        let defaults = discover_cli_local_defaults(&preset, Some(&home_str));
        assert_eq!(defaults.model_id.as_deref(), Some("claude-opus-9-1"));
        assert_eq!(defaults.reasoning_effort.as_deref(), Some("medium"));
        let names: Vec<&str> = defaults
            .models
            .iter()
            .map(|m| m.display_name.as_str())
            .collect();
        assert_eq!(names, ["Claude Opus 9.1", "Claude Sonnet 9"]);

        let mut models = vec![preset_model(&preset, "claude-legacy-1")];
        models[0].is_default = true;
        let mut source = ProviderModelsSource::Preset;
        let (model_id, effort) =
            apply_cli_local_defaults(&preset, &mut models, &mut source, defaults);
        assert_eq!(model_id.as_deref(), Some("claude-opus-9-1"));
        assert_eq!(effort.as_deref(), Some("medium"));
        assert_eq!(source, ProviderModelsSource::Hybrid);
        assert_eq!(models[0].model_id, "claude-opus-9-1");
        assert_eq!(models[2].model_id, "claude-legacy-1");
        let defaults_marked: Vec<&str> = models
            .iter()
            .filter(|m| m.is_default)
            .map(|m| m.model_id.as_str())
            .collect();
        assert_eq!(defaults_marked, ["claude-opus-9-1"]);
        assert!(models[0].supports_reasoning);
        assert_eq!(models[0].source, "live_probe");
    }

    #[test]
    fn claude_cli_defaults_fall_back_to_catalog_state() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        std::fs::write(home.join("settings.json"), r#"{"model":"default"}"#).unwrap();
        let catalog_dir = home.join("cache").join("model-catalog");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(
            catalog_dir.join("x-cc.json"),
            r#"{"catalog":{"config":{"models":[]},"state":{"thinking":{"effort":"xhigh"}}}}"#,
        )
        .unwrap();
        let preset = sample_claude_preset();
        let home_str = home.to_string_lossy().into_owned();
        let defaults = discover_cli_local_defaults(&preset, Some(&home_str));
        assert_eq!(
            defaults.model_id, None,
            "bare alias must not become a model id"
        );
        assert_eq!(defaults.reasoning_effort.as_deref(), Some("extra"));

        std::fs::write(
            home.join("settings.json"),
            r#"{"model":"default","effort":"low"}"#,
        )
        .unwrap();
        std::fs::write(
            catalog_dir.join("x-cc.json"),
            r#"{"catalog":{"state":{"model":"claude-haiku-9-0"}}}"#,
        )
        .unwrap();
        let defaults = discover_cli_local_defaults(&preset, Some(&home_str));
        assert_eq!(defaults.model_id.as_deref(), Some("claude-haiku-9-0"));
        assert_eq!(defaults.reasoning_effort.as_deref(), Some("low"));

        let mut models = Vec::new();
        let mut source = ProviderModelsSource::Preset;
        let (model_id, _) = apply_cli_local_defaults(&preset, &mut models, &mut source, defaults);
        assert_eq!(model_id.as_deref(), Some("claude-haiku-9-0"));
        assert_eq!(models.len(), 1);
        assert!(models[0].is_default);
        assert_eq!(source, ProviderModelsSource::Live);
    }

    #[cfg(unix)]
    #[test]
    fn cli_local_defaults_reject_symlinked_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tmp.path().join("outside.json");
        std::fs::write(&outside, r#"{"model":"claude-opus-9-1"}"#).unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&outside, home.join("settings.json")).unwrap();
        let preset = sample_claude_preset();
        let home_str = home.to_string_lossy().into_owned();
        let defaults = discover_cli_local_defaults(&preset, Some(&home_str));
        assert_eq!(defaults.model_id, None);
    }

    #[test]
    fn cli_local_config_reader_rejects_directories_and_oversized_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(read_local_config_bytes(tmp.path(), MAX_CLI_CONFIG_FILE_BYTES).is_none());
        let big = tmp.path().join("big.json");
        std::fs::write(&big, vec![b' '; 2048]).unwrap();
        assert!(read_local_config_bytes(&big, 1024).is_none());
        assert!(read_local_config_bytes(&big, 4096).is_some());
    }

    #[test]
    fn codex_cli_defaults_parse_top_level_config_and_models_cache() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        std::fs::write(
            home.join("config.toml"),
            "# comment\nmodel = \"gpt-9-secret\" # pinned\nmodel_reasoning_effort = 'xhigh'\n\n[projects.\"repo\"]\nmodel = \"gpt-other\"\n",
        )
        .unwrap();
        std::fs::write(
            home.join("models_cache.json"),
            r#"{"models":[
                {"slug":"gpt-9","display_name":"GPT-9","default_reasoning_level":"medium","context_window":400000,"visibility":"list"},
                {"slug":"gpt-9-secret","display_name":"GPT-9 Secret","supported_reasoning_levels":[{"effort":"low"}],"visibility":"hide"},
                {"slug":"gpt-9-hidden","display_name":"Hidden","visibility":"hide"}
            ]}"#,
        )
        .unwrap();
        std::fs::write(home.join("auth.json"), "tok_should_never_be_read").unwrap();

        let preset = sample_codex_preset();
        let home_str = home.to_string_lossy().into_owned();
        let defaults = discover_cli_local_defaults(&preset, Some(&home_str));
        assert_eq!(defaults.model_id.as_deref(), Some("gpt-9-secret"));
        assert_eq!(defaults.reasoning_effort.as_deref(), Some("extra"));
        let ids: Vec<&str> = defaults
            .models
            .iter()
            .map(|m| m.model_id.as_str())
            .collect();
        assert_eq!(ids, ["gpt-9", "gpt-9-secret"]);
        assert_eq!(defaults.models[0].context_window_tokens, Some(400_000));
        assert!(defaults.models[1].supports_reasoning);

        let mut models = Vec::new();
        let mut source = ProviderModelsSource::Preset;
        let (model_id, effort) =
            apply_cli_local_defaults(&preset, &mut models, &mut source, defaults);
        assert_eq!(model_id.as_deref(), Some("gpt-9-secret"));
        assert_eq!(effort.as_deref(), Some("extra"));
        assert_eq!(source, ProviderModelsSource::Live);
        assert!(models.iter().filter(|m| m.is_default).count() == 1);
    }

    #[test]
    fn codex_cli_effort_falls_back_to_default_model_reasoning_level() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        std::fs::write(home.join("config.toml"), "model = \"gpt-9\"\n").unwrap();
        std::fs::write(
            home.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-9","default_reasoning_level":"high"}]}"#,
        )
        .unwrap();
        let preset = sample_codex_preset();
        let home_str = home.to_string_lossy().into_owned();
        let defaults = discover_cli_local_defaults(&preset, Some(&home_str));
        assert_eq!(defaults.reasoning_effort, None);
        let mut models = Vec::new();
        let mut source = ProviderModelsSource::Preset;
        let (model_id, effort) =
            apply_cli_local_defaults(&preset, &mut models, &mut source, defaults);
        assert_eq!(model_id.as_deref(), Some("gpt-9"));
        assert_eq!(effort.as_deref(), Some("high"));
        assert_eq!(models[0].display_name, "gpt-9");
    }

    #[test]
    fn toml_top_level_parser_ignores_tables_and_other_keys() {
        let content = "model_provider = \"x\"\n[profiles.a]\nmodel = \"gpt-in-table\"\n";
        assert_eq!(parse_toml_top_level_string(content, "model"), None);
        assert_eq!(
            parse_toml_top_level_string("model = 'gpt-9'", "model").as_deref(),
            Some("gpt-9")
        );
        assert_eq!(parse_toml_top_level_string("model = gpt-9", "model"), None);
    }

    #[test]
    fn generic_cli_defaults_read_settings_model_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        std::fs::write(
            home.join("settings.json"),
            r#"{"model":{"name":"gemini-9.0-pro"},"reasoning_effort":"high"}"#,
        )
        .unwrap();
        let mut preset = sample_codex_preset();
        preset.id = "acp:gemini".to_owned();
        preset.home_dir_env = Some("GEMINI_CLI_HOME".to_owned());
        let home_str = home.to_string_lossy().into_owned();
        let defaults = discover_cli_local_defaults(&preset, Some(&home_str));
        assert_eq!(defaults.model_id.as_deref(), Some("gemini-9.0-pro"));
        assert_eq!(defaults.reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn cli_defaults_fall_back_to_preset_default_model() {
        let preset = sample_codex_preset();
        let mut models = vec![preset_model(&preset, "a-1"), preset_model(&preset, "b-2")];
        models[1].is_default = true;
        let mut source = ProviderModelsSource::Preset;
        let (model_id, effort) = apply_cli_local_defaults(
            &preset,
            &mut models,
            &mut source,
            CliLocalDefaults::default(),
        );
        assert_eq!(model_id.as_deref(), Some("b-2"));
        assert_eq!(effort, None);
        assert_eq!(
            fallback_default_model_id(&models[..1]).as_deref(),
            Some("a-1")
        );
        assert_eq!(fallback_default_model_id(&[]), None);
    }

    #[test]
    fn remote_redaction_drops_path_like_default_model() {
        let mut view = ProviderConnectionView {
            provider_id: "acp:opencode".to_owned(),
            driver_id: "acp:opencode".to_owned(),
            kind: ProviderConnectionKind::PlanCli,
            auth_layer: AuthLayer::PlanCli,
            default_display_name: "OpenCode".to_owned(),
            display_name: "OpenCode".to_owned(),
            enabled: true,
            usable: true,
            installed: true,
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
            default_endpoint: None,
            endpoint_override: None,
            auth_status: ProviderAuthStatus::Authenticated {
                plan_label: None,
                detail: None,
            },
            login_command_hint: None,
            available_models: Vec::new(),
            default_model_id: Some("/opt/models/local.gguf".to_owned()),
            default_reasoning_effort: Some("medium".to_owned()),
            checked_at_ms: 0,
        };
        redact_view_for_remote(&mut view);
        assert_eq!(view.default_model_id, None);
        assert_eq!(view.default_reasoning_effort.as_deref(), Some("medium"));

        view.default_model_id = Some("anthropic/claude-sonnet-9".to_owned());
        redact_view_for_remote(&mut view);
        assert_eq!(
            view.default_model_id.as_deref(),
            Some("anthropic/claude-sonnet-9")
        );
    }

    fn sample_builtin_provider(
        provider_id: &str,
        adapter_kind: ProviderAdapterKind,
        model_id: &str,
        model_display_name: &str,
    ) -> ProviderPresetDescriptor {
        ProviderPresetDescriptor {
            provider_id: provider_id.to_owned(),
            display_name: provider_id.to_owned(),
            adapter_kind,
            auth_scheme: ProviderAuthScheme::KeyringApiKey,
            default_endpoint: Some("https://api.example.invalid/v1".to_owned()),
            models: vec![nexum_contracts::ProviderModelPreset {
                model_id: model_id.to_owned(),
                display_name: model_display_name.to_owned(),
                context_window_tokens: 200_000,
                input_cost_per_million_usd: None,
                output_cost_per_million_usd: None,
                supports_reasoning: true,
            }],
        }
    }

    #[test]
    fn resolve_cli_update_plan_respects_priority_and_hides_abs_paths() {
        let claude = sample_claude_preset();
        let codex = sample_codex_preset();

        // update_args 優先かつ command_display に絶対パスを含まない
        let plan = resolve_cli_update_plan(
            &claude,
            Some(Path::new("/usr/local/bin/claude")),
            false,
            Some(Path::new("/usr/local/bin/npm")),
        )
        .expect("claude update plan");
        assert_eq!(plan.args, vec!["update"]);
        assert_eq!(plan.command_display, "claude update");
        assert!(!plan.command_display.contains("/usr/local/bin"));
        assert!(plan.apply_home_dir_env);

        // npm_package フォールバック（codex は update_args なし）
        let codex_plan =
            resolve_cli_update_plan(&codex, None, true, Some(Path::new("/usr/local/bin/npm")))
                .expect("codex npm plan");
        assert_eq!(
            codex_plan.args,
            vec!["install", "-g", "@agentclientprotocol/codex-acp@latest"]
        );
        assert_eq!(
            codex_plan.command_display,
            "npm install -g @agentclientprotocol/codex-acp@latest"
        );
        assert!(!codex_plan.apply_home_dir_env);

        // 未導入かつフォールバックも未導入なら None
        assert!(
            resolve_cli_update_plan(&codex, None, false, Some(Path::new("/usr/local/bin/npm")))
                .is_none()
        );
    }

    #[test]
    fn sanitize_cli_update_output_redacts_secrets_ansi_paths_and_caps_length() {
        let raw = "\x1b[32mUpdated\x1b[0m using Bearer secret_tok_123 sk-proj-abc123 npm_xyz987 ghp_tok123 AIzaSyFakeKey x-api-key: mysecret token=abc C:\\Users\\example\\bin\\cli /Users/example/.local/bin/cli";
        let sanitized = sanitize_cli_update_output(raw);
        assert!(!sanitized.contains("\x1b"));
        assert!(!sanitized.contains("secret_tok_123"));
        assert!(!sanitized.contains("sk-proj-abc123"));
        assert!(!sanitized.contains("npm_xyz987"));
        assert!(!sanitized.contains("ghp_tok123"));
        assert!(!sanitized.contains("AIzaSyFakeKey"));
        assert!(!sanitized.contains("mysecret"));
        assert!(!sanitized.contains("token=abc"));
        assert!(!sanitized.contains("C:\\Users"));
        assert!(!sanitized.contains("/Users/example"));
        assert!(sanitized.contains("[REDACTED]"));
        assert!(sanitized.contains("[PATH]"));

        let long = "a".repeat(600);
        let capped = sanitize_cli_update_output(&long);
        assert_eq!(capped.chars().count(), MAX_CLI_UPDATE_MESSAGE_CHARS);
        assert!(capped.ends_with('…'));
    }

    #[test]
    fn live_model_parsers_filter_and_merge_presets_correctly() {
        // OpenAI: 不要系除外 + プリセット維持 + Hybrid
        let openai =
            sample_builtin_provider("openai", ProviderAdapterKind::OpenAi, "gpt-5.4", "GPT-5.4");
        let openai_json = serde_json::json!({
            "data": [
                { "id": "gpt-5.5" },
                { "id": "text-embedding-3-large" },
                { "id": "gpt-4o-realtime-preview" },
                { "id": "o4-mini" },
                { "id": "whisper-1" },
                { "id": "dall-e-3" }
            ]
        });
        let (openai_models, openai_src) =
            parse_openai_models_json(&openai, &openai_json).expect("openai parsed");
        assert_eq!(openai_src, ProviderModelsSource::Hybrid);
        let ids: Vec<&str> = openai_models.iter().map(|m| m.model_id.as_str()).collect();
        assert!(ids.contains(&"gpt-5.4"));
        assert!(ids.contains(&"gpt-5.5"));
        assert!(ids.contains(&"o4-mini"));
        assert!(!ids.contains(&"text-embedding-3-large"));
        assert!(!ids.contains(&"gpt-4o-realtime-preview"));
        assert!(!ids.contains(&"whisper-1"));

        // Anthropic
        let anthropic = sample_builtin_provider(
            "anthropic",
            ProviderAdapterKind::Anthropic,
            "claude-sonnet-4-6",
            "Claude Sonnet 4.6",
        );
        let anthropic_json = serde_json::json!({
            "data": [
                { "id": "claude-sonnet-4-7", "display_name": "Claude Sonnet 4.7" }
            ]
        });
        let (anth_models, anth_src) =
            parse_anthropic_models_json(&anthropic, &anthropic_json).expect("anthropic parsed");
        assert_eq!(anth_src, ProviderModelsSource::Hybrid);
        assert!(anth_models.iter().any(|m| m.model_id == "claude-sonnet-4-7" && m.display_name == "Claude Sonnet 4.7"));

        // Gemini: models/ 除去・generateContent 必須・embedding/imagen/veo 除外
        let gemini = sample_builtin_provider(
            "gemini",
            ProviderAdapterKind::Gemini,
            "gemini-2.5-pro",
            "Gemini 2.5 Pro",
        );
        let gemini_json = serde_json::json!({
            "models": [
                {
                    "name": "models/gemini-3.0-pro",
                    "displayName": "Gemini 3.0 Pro",
                    "supportedGenerationMethods": ["generateContent"],
                    "inputTokenLimit": 2000000
                },
                {
                    "name": "models/text-embedding-004",
                    "supportedGenerationMethods": ["embedContent"]
                },
                {
                    "name": "models/imagen-3.0",
                    "supportedGenerationMethods": ["generateContent"]
                }
            ]
        });
        let (gem_models, gem_src) =
            parse_gemini_models_json(&gemini, &gemini_json).expect("gemini parsed");
        assert_eq!(gem_src, ProviderModelsSource::Hybrid);
        assert!(gem_models.iter().any(|m| m.model_id == "gemini-3.0-pro"));
        assert!(!gem_models.iter().any(|m| m.model_id.contains("embedding")));
        assert!(!gem_models.iter().any(|m| m.model_id.contains("imagen")));

        // OpenRouter: 上限 80 件キャップ
        let openrouter = sample_builtin_provider(
            "openrouter",
            ProviderAdapterKind::OpenRouter,
            "openai/gpt-4.1",
            "OpenRouter: GPT-4.1",
        );
        let or_data: Vec<Value> = (0..120)
            .map(|i| serde_json::json!({ "id": format!("vendor/model-{i}"), "name": format!("Model {i}") }))
            .collect();
        let (or_models, or_src) =
            parse_openrouter_models_json(&openrouter, &serde_json::json!({ "data": or_data }))
                .expect("openrouter parsed");
        assert_eq!(or_src, ProviderModelsSource::Hybrid);
        assert!(or_models.len() <= MAX_OPENROUTER_LIVE_MODELS + openrouter.models.len());

        // OpenAI-Compatible: ライブ取得時は placeholder custom-model ではなく Live を返す
        let compat = sample_builtin_provider(
            "openai-compatible",
            ProviderAdapterKind::OpenAiCompatible,
            "custom-model",
            "Custom Model",
        );
        let (compat_models, compat_src) = parse_openai_compatible_models_json(
            &compat,
            &serde_json::json!({ "data": [{ "id": "local-qwen-32b" }] }),
        )
        .expect("compat parsed");
        assert_eq!(compat_src, ProviderModelsSource::Live);
        assert_eq!(compat_models.len(), 1);
        assert_eq!(compat_models[0].model_id, "local-qwen-32b");
    }

    #[test]
    fn cli_models_output_parser_skips_headers_and_extracts_valid_ids() {
        let output = concat!(
            "\x1b[1mAvailable models:\x1b[0m\n",
            "Fetching models...\n",
            "---\n",
            "Note: experimental list\n",
            "Tip: run login first\n",
            "Info: using default profile\n",
            "Warning: slow network\n",
            "DeprecationWarning: old flag\n",
            "Provider: custom-provider\n",
            "Default: auto\n",
            "https://example.invalid/docs/models\n",
            "12345\n",
            "v0.1.2\n",
            "1.2.3\n",
            "2026-12-17T10:00:00Z\n",
            "foo-bar:\n",
            "foo-bar.\n",
            "gpt-4 is deprecated and will be removed soon\n",
            "gemini-2.5-pro   (default)\n",
            "- anthropic/claude-sonnet-4-6\n",
            "Error: partial warning\n",
            "plainword\n"
        );
        let ids = parse_cli_models_output(output);
        assert_eq!(ids, vec!["gemini-2.5-pro", "anthropic/claude-sonnet-4-6"]);
    }

    #[test]
    fn lan_ssrf_policy_allows_local_lan_and_blocks_cloud_metadata() {
        assert!(!is_blocked_lan_endpoint_ip(IpAddr::V4(Ipv4Addr::new(
            127, 0, 0, 1
        ))));
        assert!(!is_blocked_lan_endpoint_ip(IpAddr::V4(Ipv4Addr::new(
            192, 168, 1, 20
        ))));
        // Tailscale 等 100.64.0.0/10 は許可しつつ Alibaba Cloud IMDS (100.100.100.200) は遮断
        assert!(!is_blocked_lan_endpoint_ip(IpAddr::V4(Ipv4Addr::new(
            100, 64, 0, 1
        ))));
        assert!(is_blocked_lan_endpoint_ip(IpAddr::V4(Ipv4Addr::new(
            100, 100, 100, 200
        ))));
        assert!(is_blocked_lan_endpoint_ip(
            "::ffff:100.100.100.200".parse::<IpAddr>().expect("v6")
        ));
        assert!(is_blocked_lan_endpoint_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(is_blocked_lan_endpoint_ip(IpAddr::V4(Ipv4Addr::new(
            0, 0, 0, 0
        ))));
        assert!(is_blocked_lan_endpoint_ip(
            "fd00:ec2::254".parse::<IpAddr>().expect("v6")
        ));
        assert!(is_blocked_lan_endpoint_ip(
            "fe80::1".parse::<IpAddr>().expect("v6")
        ));
    }

    #[test]
    fn select_version_npm_package_prefers_primary_and_falls_back_to_version_pkg() {
        let codex = sample_codex_preset();
        // codex-acp が導入済みなら npm_package (@agentclientprotocol/codex-acp) を検査する
        assert_eq!(
            select_version_npm_package(&codex, true, false),
            Some("@agentclientprotocol/codex-acp")
        );
        assert_eq!(
            select_version_npm_package(&codex, true, true),
            Some("@agentclientprotocol/codex-acp")
        );
        // codex-acp 未導入かつ codex フォールバックのみ導入済みなら version_npm_package (@openai/codex)
        assert_eq!(
            select_version_npm_package(&codex, false, true),
            Some("@openai/codex")
        );
        // いずれも未導入なら None
        assert_eq!(select_version_npm_package(&codex, false, false), None);
    }

    #[test]
    fn sanitize_cli_update_output_redacts_urls_json_headers_inline_secrets_and_all_paths() {
        let raw = concat!(
            "fetch https://user:superpass@registry.example.invalid/pkg ",
            r#"{"Authorization": "Bearer json_secret_1", "x-api-key": "json_key_2", "x-goog-api-key": "json_goog_3", "token": "json_tok_4", "api_key": "json_api_5"} "#,
            "x-goog-api-key=inline_goog_6 ",
            "//registry.example.invalid/:_authToken=npm_auth_7 ",
            "MY_API_KEY=env_key_8 NPM_TOKEN=env_tok_9 APP_SECRET=env_sec_10 ",
            "ghu_user11 ghs_srv12 github_pat_13_abc AKIAIOSFODNN7EXAMPLE ASIAIOSFODNN7EXAMPLE ",
            "file:///C:/Users/example/pkg ",
            "--prefix=/Users/example/.npm-global ",
            "HOME=/home/example ",
            "USERPROFILE=C:\\Users\\example ",
            "[C:\\Users\\John Doe\\AppData\\Roaming\\npm] ",
            "\\\\fileserver\\share\\tools ",
            "/tmp/build-123 /var/log/npm.log ok"
        );
        let sanitized = sanitize_cli_update_output(raw);

        assert!(
            sanitized.contains("https://[redacted]@registry.example.invalid/pkg"),
            "userinfo not redacted: {sanitized}"
        );
        for leaked in [
            "superpass",
            "json_secret_1",
            "json_key_2",
            "json_goog_3",
            "json_tok_4",
            "json_api_5",
            "inline_goog_6",
            "npm_auth_7",
            "env_key_8",
            "env_tok_9",
            "env_sec_10",
            "ghu_user11",
            "ghs_srv12",
            "github_pat_13_abc",
            "AKIAIOSFODNN7EXAMPLE",
            "ASIAIOSFODNN7EXAMPLE",
            "file:///C:",
            "/Users/example",
            "/home/example",
            "C:\\Users\\example",
            "John Doe",
            "AppData",
            "\\\\fileserver",
            "/tmp/build-123",
            "/var/log/npm.log",
        ] {
            assert!(
                !sanitized.contains(leaked),
                "sensitive fragment `{leaked}` leaked in: {sanitized}"
            );
        }
        assert!(
            sanitized.ends_with("ok"),
            "trailing safe text preserved: {sanitized}"
        );
    }

    #[test]
    fn live_builtin_models_dispatches_on_adapter_kind_for_fork_providers() {
        let custom_openai = sample_builtin_provider(
            "acme-openai",
            ProviderAdapterKind::OpenAi,
            "gpt-5.4",
            "GPT-5.4",
        );

        assert_eq!(
            live_models_adapter_request_config(custom_openai.adapter_kind),
            Some(false)
        );
        let (models, src) = parse_live_builtin_models_by_adapter(
            &custom_openai,
            &serde_json::json!({ "data": [{ "id": "gpt-5.5" }] }),
        )
        .expect("fork openai adapter should parse live models");
        assert_eq!(src, ProviderModelsSource::Hybrid);
        assert!(
            models
                .iter()
                .any(|m| m.model_id == "gpt-5.5" && m.provider_id == "acme-openai")
        );

        assert_eq!(
            live_models_adapter_request_config(ProviderAdapterKind::OpenAiCompatible),
            Some(true)
        );
        assert_eq!(
            live_models_adapter_request_config(ProviderAdapterKind::Bedrock),
            None
        );
    }

    #[tokio::test]
    async fn aux_caches_enforce_generation_epoch_key_fingerprint_and_single_provider_eviction() {
        let storage = SqliteStorage::open_in_memory().await.expect("open db");
        let secrets = Arc::new(nexum_core::secrets::InMemorySecretStore::new());
        let mut service =
            ProviderConnectionService::new(storage, secrets, Vec::new(), HashMap::new())
                .with_remote_registry_probes(false);
        service.external_presets = vec![sample_codex_preset()];

        let start_gen = service.current_cache_generation();

        // 1. API キー指紋は生キーを含まず、キーローテーションで必ず変化する
        let fp1 = build_live_models_cache_fingerprint(
            "https://api.example.invalid/v1",
            "sk-first-secret",
            start_gen,
        );
        let fp2 = build_live_models_cache_fingerprint(
            "https://api.example.invalid/v1",
            "sk-second-secret",
            start_gen,
        );
        assert_ne!(fp1, fp2);
        assert!(!fp1.contains("sk-first-secret"));
        assert!(!fp2.contains("sk-second-secret"));

        // 2. invalidate_cache 後に古い start_gen の書き込みは latest_version_cache / live_models_cache ともに拒否される
        service.invalidate_cache().await;
        let stale_latest = store_latest_version_if_generation_matches(
            &service.latest_version_cache,
            &service.cache_generation,
            start_gen,
            "@openai/codex",
            Some("v9.9.9".to_owned()),
            1000,
        )
        .await;
        assert!(!stale_latest);
        assert!(service.latest_version_cache.read().await.is_empty());

        let stale_models = store_live_models_if_generation_matches(
            &service.live_models_cache,
            &service.cache_generation,
            start_gen,
            "openai",
            CachedLiveModels {
                models: Vec::new(),
                source: ProviderModelsSource::Live,
                fetched_at_ms: 1000,
                fingerprint: fp1,
            },
        )
        .await;
        assert!(!stale_models);
        assert!(service.live_models_cache.read().await.is_empty());

        // 3. 現行世代での書き込み後に probe_single_provider が対象エントリを破棄することを確認
        let cur_gen = service.current_cache_generation();
        assert!(
            store_latest_version_if_generation_matches(
                &service.latest_version_cache,
                &service.cache_generation,
                cur_gen,
                "@openai/codex",
                Some("v0.9.0".to_owned()),
                2000,
            )
            .await
        );
        assert!(
            store_live_models_if_generation_matches(
                &service.live_models_cache,
                &service.cache_generation,
                cur_gen,
                "acp:codex",
                CachedLiveModels {
                    models: Vec::new(),
                    source: ProviderModelsSource::Live,
                    fetched_at_ms: 2000,
                    fingerprint: "fp".to_owned(),
                },
            )
            .await
        );
        let _ = service.probe_single_provider("acp:codex").await;
        assert!(
            !service
                .latest_version_cache
                .read()
                .await
                .contains_key("@openai/codex")
        );
        assert!(
            !service
                .live_models_cache
                .read()
                .await
                .contains_key("acp:codex")
        );
    }

    #[tokio::test]
    async fn invalidate_cache_clears_observed_driver_models() {
        let storage = SqliteStorage::open_in_memory().await.expect("open db");
        let secrets = Arc::new(nexum_core::secrets::InMemorySecretStore::new());
        let service = ProviderConnectionService::new(storage, secrets, Vec::new(), HashMap::new())
            .with_remote_registry_probes(false);

        service
            .record_observed_driver_models(
                "acp:codex",
                vec![ProviderModelDescriptor {
                    model_id: "gpt-5.4".to_owned(),
                    display_name: "GPT-5.4".to_owned(),
                    provider_id: "acp:codex".to_owned(),
                    driver_id: "acp:codex".to_owned(),
                    supports_reasoning: true,
                    context_window_tokens: None,
                    is_default: true,
                    source: "live_session".to_owned(),
                }],
            )
            .await;
        assert!(
            service
                .observed_driver_models
                .read()
                .await
                .contains_key("acp:codex")
        );

        service.invalidate_cache().await;
        assert!(service.observed_driver_models.read().await.is_empty());
    }

    #[tokio::test]
    async fn verbose_subprocess_drains_without_broken_pipe_and_caps_output() {
        #[cfg(windows)]
        let (bin, args): (&str, Vec<&str>) = (
            "cmd",
            vec![
                "/C",
                "for /L %i in (1,1,200) do @echo AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            ],
        );
        #[cfg(unix)]
        let (bin, args): (&str, Vec<&str>) = (
            "sh",
            vec![
                "-c",
                "i=0; while [ $i -lt 200 ]; do printf 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\\n'; i=$((i+1)); done",
            ],
        );

        let max_bytes = 256usize;
        let (ok, output) =
            run_cli_probe_with_timeout(bin, &args, None, None, Duration::from_secs(10), max_bytes)
                .await
                .expect("verbose subprocess should complete");
        assert!(ok, "subprocess should not fail with SIGPIPE / broken pipe");
        assert_eq!(output.len(), max_bytes);
        assert!(output.starts_with("AAAA"));
    }

    #[tokio::test]
    async fn cli_update_lock_returns_conflict_when_already_running() {
        let storage = SqliteStorage::open_in_memory().await.expect("open db");
        let secrets = Arc::new(nexum_core::secrets::InMemorySecretStore::new());
        let service = ProviderConnectionService::new(storage, secrets, Vec::new(), HashMap::new())
            .with_remote_registry_probes(false);

        // ロックを手動で保持して同時実行競合を検証
        service
            .updating_providers
            .lock()
            .expect("lock")
            .insert("claude-cli".to_owned());

        let err = service
            .update_provider_cli("claude-cli")
            .await
            .expect_err("expected conflict");
        assert_eq!(err.0, ErrorCode::Conflict);

        service
            .updating_providers
            .lock()
            .expect("lock")
            .remove("claude-cli");
    }

    #[test]
    fn cli_local_defaults_handle_claude_1m_suffix_toml_bom_and_windows_path_redaction() {
        // 1. Windows スラッシュ付きドライブパスはモデル ID・リモート表示の両方で拒否・除去される
        assert!(!is_valid_cli_model_id("D:/private/model.gguf"));
        assert!(!is_valid_cli_model_id("c:/users/demo/local.gguf"));
        assert!(looks_like_local_path("D:/private/model.gguf"));
        assert!(looks_like_local_path("file:///tmp/model"));
        assert!(is_valid_cli_model_id("anthropic/claude-opus-5-5"));
        assert!(is_valid_cli_model_id("qwen2.5-coder:14b"));
        assert!(!looks_like_local_path("anthropic/claude-opus-5-5"));
        assert!(!looks_like_local_path("qwen2.5-coder:14b"));

        // 2. TOML パーサー: UTF-8 BOM / CRLF / エスケープ引用符 / 引用符内 # / [[table]] 境界
        let toml_bom = "\u{feff}model = \"gpt-6-luna\" # inline\r\nmodel_reasoning_effort = 'high'\r\n[[projects]]\r\nmodel = \"ignored\"\r\n";
        assert_eq!(
            parse_toml_top_level_string(toml_bom, "model").as_deref(),
            Some("gpt-6-luna")
        );
        assert_eq!(
            parse_toml_top_level_string(toml_bom, "model_reasoning_effort").as_deref(),
            Some("high")
        );
        assert_eq!(
            parse_toml_top_level_string("model = \"a\\\"b#c\"\n", "model").as_deref(),
            Some("a\"b#c")
        );
        assert_eq!(
            parse_toml_top_level_string("model = \"\"\"gpt-6-triple\"\"\"\n", "model").as_deref(),
            Some("gpt-6-triple")
        );

        // 3. Claude Code の [1m] サフィックス解決（具体 ID・エイリアス双方）とプレフィックス重複防止
        let tmp = tempfile::tempdir().expect("tempdir");
        let catalog_dir = tmp.path().join("cache").join("model-catalog");
        std::fs::create_dir_all(&catalog_dir).expect("mkdir");
        std::fs::write(
            catalog_dir.join("sample-cc.json"),
            r#"{"catalog":{"config":{"models":[{"id":"claude-opus-9-1","name":"Claude Opus 9.1"},{"id":"claude-sonnet-9-1","name":"Sonnet 9.1"}],"provider_alias_targets":{"opus":{"default":"claude-opus-9-1"}}}}}"#,
        )
        .expect("write catalog");
        std::fs::write(
            tmp.path().join("settings.json"),
            r#"{"model":"opus[1m]","effortLevel":"xhigh"}"#,
        )
        .expect("write settings");
        let claude_preset = sample_claude_preset();
        let discovered = discover_claude_cli_defaults(&claude_preset, tmp.path());
        assert_eq!(discovered.model_id.as_deref(), Some("claude-opus-9-1[1m]"));
        assert_eq!(discovered.reasoning_effort.as_deref(), Some("extra"));
        assert_eq!(discovered.models[0].display_name, "Claude Opus 9.1");
        assert_eq!(discovered.models[1].display_name, "Claude Sonnet 9.1");

        // 4. Generic CLI の Effort のみ指定も保持する
        let generic_tmp = tempfile::tempdir().expect("generic tempdir");
        std::fs::write(
            generic_tmp.path().join("settings.json"),
            r#"{"effortLevel":"high"}"#,
        )
        .expect("write generic");
        let generic = discover_generic_cli_defaults(generic_tmp.path());
        assert_eq!(generic.model_id, None);
        assert_eq!(generic.reasoning_effort.as_deref(), Some("high"));

        // 5. apply_cli_local_defaults: preset の context_window_tokens 引継ぎと models_source 更新・単一既定正規化
        let mut models = vec![ProviderModelDescriptor {
            model_id: "claude-opus-4-6".to_owned(),
            display_name: "Claude Opus 4.6".to_owned(),
            provider_id: claude_preset.id.clone(),
            driver_id: claude_preset.id.clone(),
            supports_reasoning: true,
            context_window_tokens: Some(200_000),
            is_default: true,
            source: "driver_catalog".to_owned(),
        }];
        let mut src = ProviderModelsSource::Preset;
        let (def_id, _) = apply_cli_local_defaults(
            &claude_preset,
            &mut models,
            &mut src,
            CliLocalDefaults {
                model_id: Some("claude-opus-9-1[1m]".to_owned()),
                reasoning_effort: None,
                models: vec![],
                model_efforts: HashMap::new(),
            },
        );
        assert_eq!(def_id.as_deref(), Some("claude-opus-9-1[1m]"));
        assert_eq!(src, ProviderModelsSource::Hybrid);
        assert_eq!(models.iter().filter(|m| m.is_default).count(), 1);
    }

    #[test]
    fn collapse_cli_effort_model_variants_collapses_tiers_and_protects_standalone_names() {
        let empty = HashSet::new();

        // 1. 複数推論レベル接尾辞付きバリアントは出現順を保持してベースモデル 1 件へ集約される
        let raw = vec![
            "gemini-4-alpha-high".to_owned(),
            "gemini-4-alpha-xhigh".to_owned(),
            "gemini-4-alpha-medium".to_owned(),
            "gemini-4-alpha-low".to_owned(),
            "gemini-4-beta-high".to_owned(),
            "gemini-4-beta-low".to_owned(),
        ];
        let collapsed = collapse_cli_effort_model_variants(raw, &empty);
        assert_eq!(
            collapsed,
            vec![
                ("gemini-4-alpha".to_owned(), true),
                ("gemini-4-beta".to_owned(), true),
            ]
        );
        let display_names: Vec<String> = collapsed
            .iter()
            .map(|(id, _)| derive_model_display_name(id))
            .collect();
        assert_eq!(display_names, vec!["Gemini 4 Alpha", "Gemini 4 Beta"]);

        // 2. 単独のモデル名および裸モデル＋別モデル `-max`（gpt-5.1-codex + gpt-5.1-codex-max 等）は誤除去されない
        let standalone = vec![
            "qwen-max".to_owned(),
            "qwen3-max".to_owned(),
            "mistral-medium".to_owned(),
            "sonar-high".to_owned(),
            "gpt-5-mini".to_owned(),
            "o3-mini".to_owned(),
            "claude-3-5-haiku".to_owned(),
            "gpt-5.1-codex".to_owned(),
            "gpt-5.1-codex-max".to_owned(),
        ];
        assert_eq!(
            collapse_cli_effort_model_variants(standalone, &empty),
            vec![
                ("qwen-max".to_owned(), false),
                ("qwen3-max".to_owned(), false),
                ("mistral-medium".to_owned(), false),
                ("sonar-high".to_owned(), false),
                ("gpt-5-mini".to_owned(), false),
                ("o3-mini".to_owned(), false),
                ("claude-3-5-haiku".to_owned(), false),
                ("gpt-5.1-codex".to_owned(), false),
                ("gpt-5.1-codex-max".to_owned(), false),
            ]
        );

        // 2b. 非集約 `-max` モデル自身の推論バリアント（qwen3-max + qwen3-max-high）は正しく集約される
        assert_eq!(
            collapse_cli_effort_model_variants(
                vec!["qwen3-max".to_owned(), "qwen3-max-high".to_owned()],
                &empty,
            ),
            vec![("qwen3-max".to_owned(), true)]
        );

        // 3. 既存プリセットまたは裸のベースモデル + 単一推論バリアントは重複せず supports_reasoning=true に統合される
        let presets: HashSet<String> = ["claude-sonnet-4-6".to_owned()].into_iter().collect();
        assert_eq!(
            collapse_cli_effort_model_variants(vec!["CLAUDE-SONNET-4-6-HIGH".to_owned()], &presets),
            vec![("CLAUDE-SONNET-4-6".to_owned(), true)]
        );
        assert_eq!(
            collapse_cli_effort_model_variants(
                vec![
                    "claude-sonnet-4-6".to_owned(),
                    "claude-sonnet-4-6-high".to_owned(),
                ],
                &empty,
            ),
            vec![("claude-sonnet-4-6".to_owned(), true)]
        );

        // 4. 推論専用の明確な接尾辞（-xhigh / -minimal）は単独でも集約する
        assert_eq!(
            collapse_cli_effort_model_variants(
                vec![
                    "model-alpha-xhigh".to_owned(),
                    "model-beta-minimal".to_owned(),
                ],
                &empty,
            ),
            vec![
                ("model-alpha".to_owned(), true),
                ("model-beta".to_owned(), true),
            ]
        );

        // 5. 出現順保持と大文字小文字を無視した重複排除（最初の正規ベース表記を保持）
        assert_eq!(
            collapse_cli_effort_model_variants(
                vec![
                    "Gemini-4-Alpha-High".to_owned(),
                    "model-z-1".to_owned(),
                    "gemini-4-alpha-low".to_owned(),
                    "MODEL-Z-1".to_owned(),
                ],
                &empty,
            ),
            vec![
                ("Gemini-4-Alpha".to_owned(), true),
                ("model-z-1".to_owned(), false),
            ]
        );
    }

    #[test]
    fn collapse_observed_driver_models_preserves_metadata_and_defaults_normalize_effort_suffix() {
        let preset = sample_codex_preset();
        let existing: HashSet<String> = HashSet::new();
        let observed = vec![
            ProviderModelDescriptor {
                model_id: "qwen3-max".to_owned(),
                display_name: "Qwen3 Max".to_owned(),
                provider_id: preset.id.clone(),
                driver_id: preset.id.clone(),
                supports_reasoning: false,
                context_window_tokens: Some(128_000),
                is_default: false,
                source: "live_session".to_owned(),
            },
            ProviderModelDescriptor {
                model_id: "gemini-4-alpha-high".to_owned(),
                display_name: "gemini-4-alpha-high".to_owned(),
                provider_id: preset.id.clone(),
                driver_id: preset.id.clone(),
                supports_reasoning: false,
                context_window_tokens: Some(1_000_000),
                is_default: true,
                source: "observed_acp".to_owned(),
            },
            ProviderModelDescriptor {
                model_id: "gemini-4-alpha-low".to_owned(),
                display_name: "gemini-4-alpha-low".to_owned(),
                provider_id: preset.id.clone(),
                driver_id: preset.id.clone(),
                supports_reasoning: false,
                context_window_tokens: None,
                is_default: false,
                source: "observed_acp".to_owned(),
            },
        ];

        let mut models = collapse_observed_driver_models(&preset.id, observed, &existing);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model_id, "qwen3-max");
        assert_eq!(models[0].display_name, "Qwen3 Max");
        assert_eq!(models[0].context_window_tokens, Some(128_000));
        assert!(!models[0].is_default);
        assert!(!models[0].supports_reasoning);
        // 集約先でも is_default / context_window_tokens / source が失われないこと
        assert_eq!(models[1].model_id, "gemini-4-alpha");
        assert_eq!(models[1].display_name, "Gemini 4 Alpha");
        assert!(models[1].supports_reasoning);
        assert!(models[1].is_default);
        assert_eq!(models[1].context_window_tokens, Some(1_000_000));
        assert_eq!(models[1].source, "observed_acp");

        // apply_cli_local_defaults: 大文字小文字を無視して集約済みベースへ正規化し、推論レベルを補完する
        let mut src = ProviderModelsSource::Live;
        let (default_model_id, default_effort) = apply_cli_local_defaults(
            &preset,
            &mut models,
            &mut src,
            CliLocalDefaults {
                model_id: Some("GEMINI-4-ALPHA-HIGH".to_owned()),
                reasoning_effort: None,
                models: Vec::new(),
                model_efforts: HashMap::new(),
            },
        );
        assert_eq!(default_model_id.as_deref(), Some("gemini-4-alpha"));
        assert_eq!(default_effort.as_deref(), Some("high"));
        assert_eq!(models.len(), 2);
        assert!(models[1].is_default);

        // 明示的な reasoning_effort が指定されている場合は接尾辞で上書きしない
        let (default_model_id2, default_effort2) = apply_cli_local_defaults(
            &preset,
            &mut models,
            &mut src,
            CliLocalDefaults {
                model_id: Some("gemini-4-alpha-high".to_owned()),
                reasoning_effort: Some("low".to_owned()),
                models: Vec::new(),
                model_efforts: HashMap::new(),
            },
        );
        assert_eq!(default_model_id2.as_deref(), Some("gemini-4-alpha"));
        assert_eq!(default_effort2.as_deref(), Some("low"));

        // 既存モデルとの大文字小文字違い一致で重複挿入・誤正規化しない（QWEN3-MAX -> qwen3-max）
        let (default_model_id3, _) = apply_cli_local_defaults(
            &preset,
            &mut models,
            &mut src,
            CliLocalDefaults {
                model_id: Some("QWEN3-MAX".to_owned()),
                reasoning_effort: None,
                models: Vec::new(),
                model_efforts: HashMap::new(),
            },
        );
        assert_eq!(default_model_id3.as_deref(), Some("qwen3-max"));
        assert_eq!(models.len(), 2);
        assert!(models[0].is_default);
    }

    #[test]
    fn derive_model_display_name_formats_title_case_and_preserves_special_tokens() {
        assert_eq!(
            derive_model_display_name("gemini-4-alpha"),
            "Gemini 4 Alpha"
        );
        assert_eq!(derive_model_display_name("gemini-4-beta"), "Gemini 4 Beta");
        assert_eq!(derive_model_display_name("gpt-5-mini"), "GPT 5 mini");
        assert_eq!(derive_model_display_name("gpt-5-nano"), "GPT 5 nano");
        assert_eq!(derive_model_display_name("o1"), "o1");
        assert_eq!(derive_model_display_name("o3-mini"), "o3 mini");
        assert_eq!(derive_model_display_name("o4-mini"), "o4 mini");
        assert_eq!(derive_model_display_name("o1-preview"), "o1 Preview");
        assert_eq!(
            derive_model_display_name("gemini-2.5-flash-lite"),
            "Gemini 2.5 Flash Lite"
        );
        assert_eq!(derive_model_display_name("deepseek-v3"), "Deepseek v3");
        assert_eq!(
            derive_model_display_name("claude-3.7-sonnet-thinking"),
            "Claude 3.7 Sonnet Thinking"
        );
        assert_eq!(derive_model_display_name("openai/gpt-5.4"), "GPT 5.4");
        assert_eq!(
            derive_model_display_name("claude-opus-5-5"),
            "Claude Opus 5 5"
        );
        assert_eq!(
            derive_model_display_name("qwen2.5-coder:14b"),
            "Qwen2.5 Coder:14b"
        );
        assert_eq!(derive_model_display_name(""), "");
        assert_eq!(
            derive_model_display_name("oモデル-テスト"),
            "Oモデル テスト"
        );
    }

    #[test]
    fn codex_app_server_protocol_preset_is_recognized_and_resolves_npm_update() {
        let preset = ExternalAgentPreset {
            id: "custom:codex-native".to_owned(),
            display_name: "Codex Native".to_owned(),
            protocol: nexum_core::presets::DriverProtocol::CodexAppServer,
            auth_layer: AuthLayer::PlanCli,
            command: "codex".to_owned(),
            args: vec!["app-server".to_owned()],
            supports_native_resume: true,
            supports_fork_session: false,
            home_dir_env: None,
            default_home_dir: None,
            login_hint: Some("codex login".to_owned()),
            version_fallback_command: None,
            update_args: None,
            npm_package: Some("@openai/codex".to_owned()),
            version_npm_package: None,
            models_args: None,
            models: Vec::new(),
        };

        assert!(is_codex_cli_preset(&preset));
        assert!(!is_claude_cli_preset(&preset));
        assert_eq!(
            select_version_npm_package(&preset, true, false),
            Some("@openai/codex")
        );

        let fake_codex = PathBuf::from("/usr/local/bin/codex");
        let fake_npm = PathBuf::from("/usr/local/bin/npm");
        let plan = resolve_cli_update_plan(&preset, Some(&fake_codex), false, Some(&fake_npm))
            .expect("npm update plan for CodexAppServer");
        assert_eq!(plan.args, vec!["install", "-g", "@openai/codex@latest"]);
        assert_eq!(plan.command_display, "npm install -g @openai/codex@latest");
        assert!(resolve_cli_update_plan(&preset, None, false, Some(&fake_npm)).is_none());
    }

    #[test]
    fn redact_view_for_peer_masks_all_local_paths_endpoint_override_and_path_models() {
        let mut view = ProviderConnectionView {
            provider_id: "openai".to_owned(),
            driver_id: "nexum-harness".to_owned(),
            kind: ProviderConnectionKind::ApiKey,
            auth_layer: AuthLayer::ApiKeyOrIam,
            default_display_name: "OpenAI".to_owned(),
            display_name: "Custom (/mnt/usb/openai)".to_owned(),
            enabled: true,
            usable: true,
            installed: true,
            detected_version: Some("1.2.3".to_owned()),
            latest_version: None,
            update_available: None,
            update_supported: true,
            update_command_label: Some("npm install -g pkg".to_owned()),
            models_source: Some(ProviderModelsSource::Live),
            resolved_binary_path: Some("/usr/local/bin/tool".to_owned()),
            default_command: Some("tool".to_owned()),
            binary_path_override: Some("C:\\tools\\tool.exe".to_owned()),
            home_dir_env_name: Some("TOOL_HOME".to_owned()),
            home_dir_override: Some("/home/tester/.tool".to_owned()),
            default_home_dir: Some("~/.tool".to_owned()),
            usage_access_enabled: true,
            has_api_key: true,
            default_endpoint: Some("https://api.openai.com/v1".to_owned()),
            endpoint_override: Some("http://10.0.0.5:8080/v1".to_owned()),
            auth_status: ProviderAuthStatus::Error {
                message: "failed to read /tmp/secret.sock and /mnt/private/key".to_owned(),
            },
            login_command_hint: None,
            available_models: vec![
                ProviderModelDescriptor {
                    model_id: "gpt-5.4".to_owned(),
                    display_name: "/tmp/local-alias/gpt-5.4".to_owned(),
                    provider_id: "openai".to_owned(),
                    driver_id: "nexum-harness".to_owned(),
                    supports_reasoning: true,
                    context_window_tokens: Some(400_000),
                    is_default: true,
                    source: "live_probe".to_owned(),
                },
                ProviderModelDescriptor {
                    model_id: "/var/models/local-gguf".to_owned(),
                    display_name: "Local GGUF".to_owned(),
                    provider_id: "openai".to_owned(),
                    driver_id: "nexum-harness".to_owned(),
                    supports_reasoning: false,
                    context_window_tokens: None,
                    is_default: false,
                    source: "live_probe".to_owned(),
                },
                ProviderModelDescriptor {
                    model_id: "C:\\models\\private.bin".to_owned(),
                    display_name: "Private Bin".to_owned(),
                    provider_id: "openai".to_owned(),
                    driver_id: "nexum-harness".to_owned(),
                    supports_reasoning: false,
                    context_window_tokens: None,
                    is_default: false,
                    source: "live_probe".to_owned(),
                },
            ],
            default_model_id: Some("/opt/models/secret".to_owned()),
            default_reasoning_effort: Some("high".to_owned()),
            checked_at_ms: 1_700_000_000_000,
        };

        redact_view_for_peer(&mut view);

        assert_eq!(view.display_name, "OpenAI");
        assert_eq!(view.resolved_binary_path, None);
        assert_eq!(view.binary_path_override, None);
        assert_eq!(view.home_dir_override, None);
        assert_eq!(view.default_home_dir, None);
        assert!(!view.update_supported);
        assert_eq!(view.update_command_label, None);
        assert_eq!(view.endpoint_override, None);
        assert_eq!(view.default_model_id, None);
        assert_eq!(view.default_reasoning_effort.as_deref(), Some("high"));
        assert_eq!(view.available_models.len(), 1);
        assert_eq!(view.available_models[0].model_id, "gpt-5.4");
        assert_eq!(view.available_models[0].display_name, "gpt-5.4");
        assert_eq!(
            view.auth_status,
            ProviderAuthStatus::Error {
                message: "プロバイダー接続エラーが発生しました".to_owned(),
            }
        );

        // パス断片を含まない任意エラー文面でもピア向けには固定汎用文面へ置換される
        let mut generic_err = view.clone();
        generic_err.auth_status = ProviderAuthStatus::Error {
            message: "internal upstream error on host-a".to_owned(),
        };
        redact_view_for_peer(&mut generic_err);
        assert_eq!(
            generic_err.auth_status,
            ProviderAuthStatus::Error {
                message: "プロバイダー接続エラーが発生しました".to_owned(),
            }
        );

        // NotInstalled の expected_command もデフォルトコマンドへ秘匿される
        let mut not_installed = view.clone();
        not_installed.auth_status = ProviderAuthStatus::NotInstalled {
            expected_command: "/home/tester/bin/custom-tool".to_owned(),
        };
        redact_view_for_peer(&mut not_installed);
        assert_eq!(
            not_installed.auth_status,
            ProviderAuthStatus::NotInstalled {
                expected_command: "tool".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn peek_cached_for_peer_is_non_blocking_when_cold_and_redacts_when_warm() {
        let storage = SqliteStorage::open_in_memory()
            .await
            .expect("connect sqlite");
        let secrets = Arc::new(nexum_core::secrets::InMemorySecretStore::new());
        let service = ProviderConnectionService::new(storage, secrets, Vec::new(), HashMap::new())
            .with_remote_registry_probes(false);

        // キャッシュ未構築時はプローブせず即座に None を返す
        assert!(service.peek_cached_for_peer().await.is_none());

        // キャッシュ書き込み後は redact_view_for_peer 済み一覧を返す
        let sample = ProviderConnectionView {
            provider_id: "codex".to_owned(),
            driver_id: "acp:codex".to_owned(),
            kind: ProviderConnectionKind::PlanCli,
            auth_layer: AuthLayer::PlanCli,
            default_display_name: "Codex".to_owned(),
            display_name: "Codex".to_owned(),
            enabled: true,
            usable: true,
            installed: true,
            detected_version: Some("1.0.0".to_owned()),
            latest_version: None,
            update_available: None,
            update_supported: true,
            update_command_label: Some("npm i -g @openai/codex".to_owned()),
            models_source: Some(ProviderModelsSource::Live),
            resolved_binary_path: Some("/usr/local/bin/codex".to_owned()),
            default_command: Some("codex".to_owned()),
            binary_path_override: Some("/opt/bin/codex".to_owned()),
            home_dir_env_name: None,
            home_dir_override: Some("/home/tester/.codex".to_owned()),
            default_home_dir: None,
            usage_access_enabled: true,
            has_api_key: false,
            default_endpoint: None,
            endpoint_override: Some("http://192.168.1.50:11434".to_owned()),
            auth_status: ProviderAuthStatus::Authenticated {
                plan_label: Some("Pro".to_owned()),
                detail: None,
            },
            login_command_hint: None,
            available_models: vec![ProviderModelDescriptor {
                model_id: "gpt-5.4".to_owned(),
                display_name: "GPT-5.4".to_owned(),
                provider_id: "codex".to_owned(),
                driver_id: "acp:codex".to_owned(),
                supports_reasoning: true,
                context_window_tokens: Some(400_000),
                is_default: true,
                source: "live_probe".to_owned(),
            }],
            default_model_id: Some("gpt-5.4".to_owned()),
            default_reasoning_effort: Some("medium".to_owned()),
            checked_at_ms: 1_700_000_000_000,
        };
        let list = ProviderConnectionsListResult {
            providers: vec![sample],
            checked_at_ms: 1_700_000_000_000,
        };
        assert!(
            service
                .store_cache_if_generation_matches(service.current_cache_generation(), list)
                .await
        );

        let peeked = service
            .peek_cached_for_peer()
            .await
            .expect("warm cache must return redacted providers");
        assert_eq!(peeked.len(), 1);
        assert_eq!(peeked[0].resolved_binary_path, None);
        assert_eq!(peeked[0].binary_path_override, None);
        assert_eq!(peeked[0].home_dir_override, None);
        assert_eq!(peeked[0].endpoint_override, None);
        assert!(!peeked[0].update_supported);
        assert_eq!(peeked[0].default_model_id.as_deref(), Some("gpt-5.4"));
    }
}
