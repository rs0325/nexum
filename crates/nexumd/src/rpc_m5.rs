#![forbid(unsafe_code)]
//! M5 JSON-RPC 2.0 ハンドラ群（遠隔アクセス・Web Push / Webhook・セッション移植・異種ドライバーフォーク 全 16 メソッド）。

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use nexum_contracts::remote_pwa::rpc_methods;
use nexum_contracts::{
    AttentionKind, DaemonEvent, ErrorCode, ExecutionTarget, ImportCandidateSummary,
    ImportContinuationMode, ImportDiscoverParams, ImportDiscoverResult, ImportExecuteParams,
    ImportExecuteResult, ImportPreviewParams, ImportedSessionRecord, PushSubscribeParams,
    PushSubscriptionListResult, PushSubscriptionRecord, PushSubscriptionSummary, PushTestParams,
    PushUnsubscribeParams, PushUnsubscribeResult, PushVapidPublicKeyResult,
    PushWebhookDeleteParams, PushWebhookDeleteResult, PushWebhookListResult,
    PushWebhookUpsertParams, RemoteAccessStatusResult, RemoteDeviceListResult,
    RemoteDeviceRevokeParams, RemoteDeviceRevokeResult, RemotePairingStartParams,
    SessionForkParams, SessionStatus, SessionSummary,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::importer::ImportError;
use nexum_core::security::{mask_webhook_url, validate_confined_workdir};
use nexum_importer::{ImporterRegistry, conversation_to_fts_entries, turns_to_normalized_events};
use nexum_storage::{StoredPushSubscription, UpsertPushSubscription, UpsertPushWebhook};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::AppState;
use crate::auth::{self, AuthContext};
use crate::orchestrator::{path_is_within, paths_equal};
use crate::remote_auth::{self, RemoteAuthError};
use crate::rpc::RpcError;
use crate::web_push::{self, PushError, WebhookSecretPayload};

const ALL_ATTENTION_KINDS: [AttentionKind; 5] = [
    AttentionKind::ToolApproval,
    AttentionKind::ClarificationQuestion,
    AttentionKind::LeaseConflict,
    AttentionKind::SecretInput,
    AttentionKind::StageOrBudgetGate,
];

impl From<RemoteAuthError> for RpcError {
    fn from(err: RemoteAuthError) -> Self {
        Self::new(err.error_code(), err.to_string())
    }
}

impl From<PushError> for RpcError {
    fn from(err: PushError) -> Self {
        Self::new(err.error_code(), err.to_string())
    }
}

impl From<ImportError> for RpcError {
    fn from(err: ImportError) -> Self {
        Self::new(err.error_code(), err.to_string())
    }
}

/// M5 追加 16 RPC メソッドをディスパッチする。該当しない場合は `None` を返す。
pub(crate) async fn try_dispatch_m5_method(
    state: &Arc<AppState>,
    auth_ctx: &AuthContext,
    method: &str,
    params: Option<Value>,
) -> Option<Result<Value, RpcError>> {
    match method {
        rpc_methods::REMOTE_ACCESS_STATUS => {
            Some(handle_remote_access_status(state, auth_ctx).await)
        }
        rpc_methods::REMOTE_ACCESS_PAIRING_START => Some(match parse_params(params) {
            Ok(p) => handle_remote_access_pairing_start(state, auth_ctx, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::REMOTE_ACCESS_DEVICE_LIST => {
            Some(handle_remote_access_device_list(state, auth_ctx).await)
        }
        rpc_methods::REMOTE_ACCESS_DEVICE_REVOKE => Some(match parse_params(params) {
            Ok(p) => handle_remote_access_device_revoke(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::PUSH_VAPID_PUBLIC_KEY => Some(handle_push_vapid_public_key(state)),
        rpc_methods::PUSH_SUBSCRIBE => Some(match parse_params(params) {
            Ok(p) => handle_push_subscribe(state, auth_ctx, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::PUSH_UNSUBSCRIBE => Some(match parse_params(params) {
            Ok(p) => handle_push_unsubscribe(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::PUSH_SUBSCRIPTION_LIST => Some(handle_push_subscription_list(state).await),
        rpc_methods::PUSH_TEST => Some(match parse_optional_params(params) {
            Ok(p) => handle_push_test(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::PUSH_WEBHOOK_LIST => Some(handle_push_webhook_list(state).await),
        rpc_methods::PUSH_WEBHOOK_UPSERT => Some(match parse_params(params) {
            Ok(p) => handle_push_webhook_upsert(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::PUSH_WEBHOOK_DELETE => Some(match parse_params(params) {
            Ok(p) => handle_push_webhook_delete(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::IMPORT_DISCOVER => Some(match parse_optional_params(params) {
            Ok(p) => handle_import_discover(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::IMPORT_PREVIEW => Some(match parse_params(params) {
            Ok(p) => handle_import_preview(p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::IMPORT_EXECUTE => Some(match parse_params(params) {
            Ok(p) => handle_import_execute(state, p).await,
            Err(err) => Err(err),
        }),
        rpc_methods::SESSION_FORK => Some(match parse_params(params) {
            Ok(p) => handle_session_fork(state, p).await,
            Err(err) => Err(err),
        }),
        _ => None,
    }
}

// =========================================================================
// 1. remote_access.*
// =========================================================================

async fn handle_remote_access_status(
    state: &Arc<AppState>,
    auth_ctx: &AuthContext,
) -> Result<Value, RpcError> {
    let now = unix_time_ms();
    let devices = state.storage.list_passkey_devices(now).await?;
    let active_device_count =
        u32::try_from(devices.iter().filter(|d| d.revoked_at_ms.is_none()).count())
            .unwrap_or(u32::MAX);

    let mut origins: BTreeSet<String> = auth::collect_allowed_remote_origins(state)
        .await
        .into_iter()
        .collect();
    if let Some(ts_origin) = detect_tailscale_rp_origin().await {
        origins.insert(ts_origin);
    }
    let detected_rp_origins: Vec<String> = origins.into_iter().collect();
    let recommended_tailscale_command =
        format!("tailscale serve --bg http://127.0.0.1:{}", state.bound_port);

    to_json_value(RemoteAccessStatusResult {
        auth_mode: auth_ctx.auth_mode(),
        current_device_id: auth_ctx.device_id().map(str::to_owned),
        active_device_count,
        recommended_tailscale_command,
        detected_rp_origins,
    })
}

/// ローカル OS の `tailscale status --json` から `Self.DNSName` を短タイムアウトで検出し、
/// 有効な `https://<dns_name>` RP Origin を返す（未導入・タイムアウト・失敗時は無エラーで `None`）。
async fn detect_tailscale_rp_origin() -> Option<String> {
    let mut cmd = tokio::process::Command::new("tailscale");
    cmd.args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = tokio::time::timeout(Duration::from_millis(500), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let parsed: Value = serde_json::from_slice(&output.stdout).ok()?;
    let dns_name = parsed
        .get("Self")
        .and_then(|s| s.get("DNSName"))
        .and_then(Value::as_str)?
        .trim()
        .trim_end_matches('.');
    if dns_name.is_empty() {
        return None;
    }

    let candidate = format!("https://{dns_name}");
    remote_auth::validate_rp_origin(&candidate)
        .ok()
        .map(|normalized| normalized.origin)
}

async fn handle_remote_access_pairing_start(
    state: &Arc<AppState>,
    auth_ctx: &AuthContext,
    params: RemotePairingStartParams,
) -> Result<Value, RpcError> {
    if !matches!(auth_ctx, AuthContext::Loopback) {
        return Err(RpcError::new(
            ErrorCode::ForbiddenOrigin,
            "remote_access.pairing.start is restricted to local loopback sessions",
        ));
    }

    let normalized = remote_auth::validate_rp_origin(&params.rp_origin)?;
    let result = state
        .remote_auth
        .start_pairing(
            &state.storage,
            &normalized.origin,
            params.device_label_hint,
            unix_time_ms(),
        )
        .await?;

    if let Ok(mut guard) = state.known_rp_origins.lock() {
        guard.insert(normalized.origin);
    }

    to_json_value(result)
}

async fn handle_remote_access_device_list(
    state: &Arc<AppState>,
    auth_ctx: &AuthContext,
) -> Result<Value, RpcError> {
    let devices = state.storage.list_passkey_devices(unix_time_ms()).await?;
    to_json_value(RemoteDeviceListResult {
        devices,
        current_device_id: auth_ctx.device_id().map(str::to_owned),
    })
}

async fn handle_remote_access_device_revoke(
    state: &Arc<AppState>,
    params: RemoteDeviceRevokeParams,
) -> Result<Value, RpcError> {
    let device_id = params.device_id.trim();
    if device_id.is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "device_id must not be empty",
        ));
    }

    let outcome = remote_auth::revoke_device_full(
        &state.storage,
        &state.remote_sessions,
        device_id,
        unix_time_ms(),
    )
    .await?;

    if outcome.revoked {
        let _ = state
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::RemoteDeviceRevoked {
                    device_id: device_id.to_owned(),
                },
            )
            .await;
    }

    for sub_id in outcome.removed_subscription_ids {
        let _ = state
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::PushSubscriptionRemoved {
                    subscription_id: sub_id,
                    reason: "device_revoked".to_owned(),
                },
            )
            .await;
    }

    to_json_value(RemoteDeviceRevokeResult {
        revoked: outcome.revoked,
        disconnected_sessions: outcome.disconnected_sessions,
    })
}

// =========================================================================
// 2. push.*
// =========================================================================

fn handle_push_vapid_public_key(state: &Arc<AppState>) -> Result<Value, RpcError> {
    to_json_value(PushVapidPublicKeyResult {
        public_key_b64url: state.push_service.public_key_b64url().to_owned(),
    })
}

async fn handle_push_subscribe(
    state: &Arc<AppState>,
    auth_ctx: &AuthContext,
    params: PushSubscribeParams,
) -> Result<Value, RpcError> {
    state.push_service.validate_subscription_params(&params)?;

    let enabled_kinds = match params.enabled_kinds {
        Some(kinds) if !kinds.is_empty() => kinds,
        _ => ALL_ATTENTION_KINDS.to_vec(),
    };

    let stored = state
        .storage
        .upsert_push_subscription(&UpsertPushSubscription {
            subscription_id: new_id("psub"),
            device_id: auth_ctx.device_id().map(str::to_owned),
            endpoint: params.endpoint.trim().to_owned(),
            p256dh_b64url: params.p256dh_b64url.trim().to_owned(),
            auth_b64url: params.auth_b64url.trim().to_owned(),
            enabled_kinds,
            now_ms: unix_time_ms(),
        })
        .await?;

    let record = stored_subscription_to_record(stored);
    let _ = state
        .events
        .publish_daemon_event(
            None,
            DaemonEvent::PushSubscriptionUpdated {
                subscription: PushSubscriptionSummary::from(record.clone()),
            },
        )
        .await;

    to_json_value(record)
}

async fn handle_push_unsubscribe(
    state: &Arc<AppState>,
    params: PushUnsubscribeParams,
) -> Result<Value, RpcError> {
    let sub_id_opt = params
        .subscription_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let endpoint_opt = params
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if sub_id_opt.is_none() && endpoint_opt.is_none() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "either subscription_id or endpoint must be provided",
        ));
    }

    let (removed, removed_id) = if let Some(sub_id) = sub_id_opt {
        let deleted = state.storage.delete_push_subscription_by_id(sub_id).await?;
        (deleted, deleted.then(|| sub_id.to_owned()))
    } else if let Some(endpoint) = endpoint_opt {
        let existing_id = state
            .storage
            .list_push_subscriptions()
            .await?
            .into_iter()
            .find(|s| s.endpoint == endpoint)
            .map(|s| s.subscription_id);
        let deleted = state
            .storage
            .delete_push_subscription_by_endpoint(endpoint)
            .await?;
        (deleted, if deleted { existing_id } else { None })
    } else {
        (false, None)
    };

    if let Some(sub_id) = removed_id {
        let _ = state
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::PushSubscriptionRemoved {
                    subscription_id: sub_id,
                    reason: "unsubscribed".to_owned(),
                },
            )
            .await;
    }

    to_json_value(PushUnsubscribeResult { removed })
}

async fn handle_push_subscription_list(state: &Arc<AppState>) -> Result<Value, RpcError> {
    let subs = state.storage.list_push_subscriptions().await?;
    let subscriptions: Vec<PushSubscriptionSummary> = subs
        .into_iter()
        .map(|s| PushSubscriptionSummary::from(stored_subscription_to_record(s)))
        .collect();
    to_json_value(PushSubscriptionListResult { subscriptions })
}

async fn handle_push_test(
    state: &Arc<AppState>,
    params: PushTestParams,
) -> Result<Value, RpcError> {
    let report = state.push_service.send_test_push(&params).await?;
    for sub_id in &report.removed_gone_ids {
        let _ = state
            .events
            .publish_daemon_event(
                None,
                DaemonEvent::PushSubscriptionRemoved {
                    subscription_id: sub_id.clone(),
                    reason: "subscription_gone".to_owned(),
                },
            )
            .await;
    }
    to_json_value(report.into_push_test_result())
}

async fn handle_push_webhook_list(state: &Arc<AppState>) -> Result<Value, RpcError> {
    let stored = state.storage.list_push_webhooks().await?;
    let webhooks = stored.into_iter().map(|w| w.record).collect();
    to_json_value(PushWebhookListResult { webhooks })
}

async fn handle_push_webhook_upsert(
    state: &Arc<AppState>,
    params: PushWebhookUpsertParams,
) -> Result<Value, RpcError> {
    let name = params.name.trim();
    if name.is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "webhook name must not be empty",
        ));
    }

    let requested_id = params
        .webhook_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let existing = match requested_id {
        Some(id) => state.storage.get_push_webhook(id).await?,
        None => None,
    };

    let mut prev_secret: Option<WebhookSecretPayload> = None;
    let mut secret_mutated = false;
    let is_new = existing.is_none();

    let (webhook_id, secret_ref, masked_url) = if let Some(prev) = existing {
        let secret_ref = prev.secret_ref;
        let masked_url = if let Some(raw_url) = params
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            prev_secret = state.push_service.load_webhook_secret(&secret_ref).ok();
            let bearer = match params.bearer_token.as_deref() {
                Some(tok) => Some(tok.to_owned()),
                None => prev_secret.as_ref().and_then(|s| s.bearer_token.clone()),
            };
            state
                .push_service
                .store_webhook_secret(&secret_ref, raw_url, bearer.as_deref())?;
            secret_mutated = true;
            mask_webhook_url(raw_url)
        } else {
            if let Some(new_bearer) = params.bearer_token.as_deref() {
                let loaded = state.push_service.load_webhook_secret(&secret_ref)?;
                state.push_service.store_webhook_secret(
                    &secret_ref,
                    &loaded.url,
                    Some(new_bearer),
                )?;
                prev_secret = Some(loaded);
                secret_mutated = true;
            }
            prev.record.masked_url
        };
        (prev.record.webhook_id, secret_ref, masked_url)
    } else {
        let raw_url = params
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RpcError::new(
                    ErrorCode::InvalidParams,
                    "url is required when creating a new webhook",
                )
            })?;
        let webhook_id = requested_id
            .map(str::to_owned)
            .unwrap_or_else(|| new_id("wh"));
        let secret_ref = web_push::webhook_secret_ref(&webhook_id);
        state.push_service.store_webhook_secret(
            &secret_ref,
            raw_url,
            params.bearer_token.as_deref(),
        )?;
        secret_mutated = true;
        let masked_url = mask_webhook_url(raw_url);
        (webhook_id, secret_ref, masked_url)
    };

    let enabled_kinds = if params.enabled_kinds.is_empty() {
        ALL_ATTENTION_KINDS.to_vec()
    } else {
        params.enabled_kinds
    };

    let saved = match state
        .storage
        .upsert_push_webhook(&UpsertPushWebhook {
            webhook_id,
            kind: params.kind,
            name: name.to_owned(),
            masked_url,
            secret_ref: secret_ref.clone(),
            enabled: params.enabled,
            enabled_kinds,
            now_ms: unix_time_ms(),
        })
        .await
    {
        Ok(saved) => saved,
        Err(err) => {
            if secret_mutated {
                if is_new {
                    let _ = state.push_service.delete_webhook_secret(&secret_ref);
                } else if let Some(old) = prev_secret {
                    let _ = state.push_service.store_webhook_secret(
                        &secret_ref,
                        &old.url,
                        old.bearer_token.as_deref(),
                    );
                } else {
                    let _ = state.push_service.delete_webhook_secret(&secret_ref);
                }
            }
            return Err(err.into());
        }
    };

    to_json_value(saved.record)
}

async fn handle_push_webhook_delete(
    state: &Arc<AppState>,
    params: PushWebhookDeleteParams,
) -> Result<Value, RpcError> {
    let webhook_id = params.webhook_id.trim();
    if webhook_id.is_empty() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "webhook_id must not be empty",
        ));
    }

    let removed_ref = state.storage.delete_push_webhook(webhook_id).await?;
    let deleted = if let Some(secret_ref) = removed_ref {
        let _ = state.push_service.delete_webhook_secret(&secret_ref);
        true
    } else {
        false
    };

    to_json_value(PushWebhookDeleteResult { deleted })
}

// =========================================================================
// 3. import.* & session.fork
// =========================================================================

async fn handle_import_discover(
    state: &Arc<AppState>,
    params: ImportDiscoverParams,
) -> Result<Value, RpcError> {
    let source_kinds = params.source_kinds;
    let custom_path = params
        .custom_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let limit = params.limit.map(|l| l as usize);

    let (discovered, driver_map) = tokio::task::spawn_blocking(move || {
        let registry = ImporterRegistry::with_builtin_and_extensions();
        let files =
            registry.discover_with_limit(source_kinds.as_deref(), custom_path.as_deref(), limit);
        let mut drivers = std::collections::HashMap::new();
        for f in &files {
            if !drivers.contains_key(&f.source_kind)
                && let Some(imp) = registry.get(f.source_kind)
            {
                drivers.insert(
                    f.source_kind,
                    imp.default_native_driver_id().map(str::to_owned),
                );
            }
        }
        (files, drivers)
    })
    .await
    .map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("import discover task failed: {err}"),
        )
    })?;

    let workspaces = state.storage.list_workspaces().await?;
    let imported = state.storage.list_imported_sessions(None).await?;
    let imported_map: HashMap<String, String> = imported
        .into_iter()
        .map(|rec| (rec.source_session_key, rec.session_id))
        .collect();

    let candidates = discovered
        .into_iter()
        .map(|item| {
            let matched_ws = item.cwd_hint.as_deref().and_then(|cwd| {
                let cwd_path = Path::new(cwd);
                workspaces.iter().find(|ws| {
                    let ws_path = Path::new(&ws.root_path);
                    paths_equal(cwd_path, ws_path) || path_is_within(cwd_path, ws_path)
                })
            });
            let matched_workspace_id = matched_ws.map(|ws| ws.workspace_id.clone());
            let matched_workspace_name = matched_ws.map(|ws| ws.name.clone());
            let native_resume_driver_id = driver_map.get(&item.source_kind).cloned().flatten();
            let native_resume_available = native_resume_driver_id.is_some();
            let existing_session_id = imported_map.get(&item.source_session_key).cloned();
            let already_imported = existing_session_id.is_some();

            ImportCandidateSummary {
                source_kind: item.source_kind,
                source_path: item.path.to_string_lossy().into_owned(),
                source_display_hint: item.source_display_hint,
                source_session_key: item.source_session_key,
                title: item.title,
                cwd_hint: item.cwd_hint,
                worktree_path_hint: None,
                source_provider_hint: None,
                resolved_workspace_root: None,
                matched_workspace_id,
                matched_workspace_name,
                workspace_will_be_created: false,
                file_size_bytes: item.file_size_bytes,
                modified_at_ms: item.modified_at_ms,
                already_imported,
                existing_session_id,
                native_resume_available,
                native_resume_driver_id,
            }
        })
        .collect();

    to_json_value(ImportDiscoverResult { candidates })
}

async fn handle_import_preview(params: ImportPreviewParams) -> Result<Value, RpcError> {
    let source_kind = params.source_kind;
    let source_path = PathBuf::from(params.source_path.trim());
    let source_session_key = params.source_session_key;

    let preview = tokio::task::spawn_blocking(move || {
        let registry = ImporterRegistry::with_builtin_and_extensions();
        registry.preview_session(source_kind, &source_path, source_session_key.as_deref())
    })
    .await
    .map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("import preview task failed: {err}"),
        )
    })??;

    to_json_value(preview)
}

async fn handle_import_execute(
    state: &Arc<AppState>,
    params: ImportExecuteParams,
) -> Result<Value, RpcError> {
    let workspace_id = params
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::InvalidParams,
                "workspace_id is required until auto workspace resolution is enabled",
            )
        })?;
    let workspace = state
        .storage
        .get_workspace(workspace_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace not found: {workspace_id}"),
            )
        })?;

    let source_kind = params.source_kind;
    let source_path = PathBuf::from(params.source_path.trim());
    let source_session_key = params.source_session_key;
    let bundle = tokio::task::spawn_blocking(move || {
        let registry = ImporterRegistry::with_builtin_and_extensions();
        registry.parse_session(source_kind, &source_path, source_session_key.as_deref())
    })
    .await
    .map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("import execute task failed: {err}"),
        )
    })??;
    let conversation = bundle.conversation;

    if state
        .storage
        .find_imported_session_by_key(&workspace.workspace_id, &conversation.source_session_key)
        .await?
        .is_some()
    {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!(
                "session '{}' is already imported into workspace '{}'",
                conversation.source_session_key, workspace.workspace_id
            ),
        ));
    }

    let bind_native = params.bind_native_resume.unwrap_or(true)
        && conversation.native_resume_supported
        && conversation.native_resume_driver_id.is_some()
        && conversation.upstream_session_id.is_some();

    let continuation_mode = if bind_native {
        ImportContinuationMode::NativeResume
    } else {
        ImportContinuationMode::ReadOnlyArchive
    };

    let (driver_id, external_session_id, native_resume_driver_id) = if bind_native {
        let drv = conversation
            .native_resume_driver_id
            .clone()
            .unwrap_or_else(|| format!("import:{}", conversation.source_kind.as_str()));
        (
            drv.clone(),
            conversation.upstream_session_id.clone(),
            Some(drv),
        )
    } else {
        (
            format!("import:{}", conversation.source_kind.as_str()),
            None,
            None,
        )
    };

    let title = params
        .title_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| conversation.title.clone());

    let now = unix_time_ms();
    let session_id = new_id("ses");
    let import_id = new_id("imp");

    let normalized_events = turns_to_normalized_events(
        &conversation.turns,
        if bind_native {
            external_session_id.as_deref()
        } else {
            None
        },
    );
    let fts_entries = conversation_to_fts_entries(&conversation);

    let imported_turn_count = u32::try_from(conversation.turns.len()).unwrap_or(u32::MAX);
    let imported_message_count = u32::try_from(fts_entries.len()).unwrap_or(u32::MAX);
    let imported_event_count = u32::try_from(normalized_events.len()).unwrap_or(u32::MAX);

    let session = SessionSummary {
        session_id: session_id.clone(),
        workspace_id: workspace.workspace_id.clone(),
        driver_id,
        external_session_id,
        parent_session_id: None,
        title,
        status: SessionStatus::Idle,
        target: ExecutionTarget::Local {
            working_dir: workspace.root_path.clone(),
        },
        worktree_path: None,
        model_override: None,
        harness_name: None,
        harness_role: None,
        workflow_run_id: None,
        workflow_stage_id: None,
        last_error: None,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let import_record = ImportedSessionRecord {
        import_id,
        session_id: session_id.clone(),
        workspace_id: workspace.workspace_id.clone(),
        source_kind: conversation.source_kind,
        source_session_key: conversation.source_session_key.clone(),
        source_file_sha256: conversation.source_file_sha256.clone(),
        source_display_hint: conversation.source_display_hint.clone(),
        upstream_session_id: conversation.upstream_session_id.clone(),
        native_resume_supported: bind_native,
        native_resume_driver_id,
        imported_turn_count,
        imported_message_count,
        imported_event_count,
        imported_at_ms: now,
    };

    let events_with_ts: Vec<_> = normalized_events.into_iter().map(|ev| (ev, now)).collect();
    let messages_with_ts: Vec<_> = fts_entries
        .into_iter()
        .map(|m| (m.turn_id, m.role, m.content, m.timestamp_ms.unwrap_or(now)))
        .collect();

    let (persisted_record, persisted_session) = state
        .events
        .import_session_atomic(
            session,
            events_with_ts,
            messages_with_ts,
            import_record,
            continuation_mode,
            bundle.source_provider_hint,
            false,
        )
        .await?;

    let _ = state
        .events
        .publish_daemon_event(
            Some(&persisted_session.session_id),
            DaemonEvent::SessionImported {
                import_record: persisted_record.clone(),
                session: Box::new(persisted_session.clone()),
            },
        )
        .await;

    to_json_value(ImportExecuteResult {
        import_record: persisted_record,
        session: persisted_session,
        workspace,
        workspace_created: false,
        continuation_mode,
    })
}

async fn handle_session_fork(
    state: &Arc<AppState>,
    params: SessionForkParams,
) -> Result<Value, RpcError> {
    let source = state
        .storage
        .get_session(&params.source_session_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("source session not found: {}", params.source_session_id),
            )
        })?;

    let workspace = state
        .storage
        .get_workspace(&source.workspace_id)
        .await?
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("workspace not found: {}", source.workspace_id),
            )
        })?;

    let _driver = state.drivers.get(&params.target_driver_id).ok_or_else(|| {
        RpcError::new(
            ErrorCode::DriverUnavailable,
            format!("target driver not found: {}", params.target_driver_id),
        )
    })?;

    let worktree_paths: Vec<PathBuf> = if workspace.is_git_repo {
        state
            .worktrees
            .list_worktrees(Path::new(&workspace.root_path))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|wt| PathBuf::from(wt.path))
            .collect()
    } else {
        Vec::new()
    };

    let mut allowed_roots = vec![PathBuf::from(&workspace.root_path)];
    allowed_roots.extend(worktree_paths.iter().cloned());

    let validated_worktree = match params.worktree_path.as_deref() {
        Some(raw_wt) => {
            let confined = validate_confined_workdir(Path::new(raw_wt), &allowed_roots)?;
            if !worktree_paths.iter().any(|wt| paths_equal(&confined, wt)) {
                return Err(RpcError::new(
                    ErrorCode::PathDenied,
                    format!("worktree_path is not a registered worktree: {raw_wt}"),
                ));
            }
            Some(confined.to_string_lossy().into_owned())
        }
        None => source.worktree_path.clone(),
    };

    let effective_working_dir =
        validated_worktree
            .clone()
            .unwrap_or_else(|| match &source.target {
                ExecutionTarget::Local { working_dir } => working_dir.clone(),
                ExecutionTarget::SshLease { .. } => workspace.root_path.clone(),
            });

    let use_native_fork = params.use_native_fork_if_supported.unwrap_or(false)
        && params.target_driver_id == "claude-cli"
        && source.driver_id == "claude-cli"
        && source.external_session_id.is_some();

    let external_session_id = if use_native_fork {
        source.external_session_id.clone()
    } else {
        None
    };

    let title = params
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Fork: {}", source.title));

    let now = unix_time_ms();
    let session_id = new_id("ses");
    let target = ExecutionTarget::Local {
        working_dir: effective_working_dir,
    };

    let summary = SessionSummary {
        session_id: session_id.clone(),
        workspace_id: workspace.workspace_id,
        driver_id: params.target_driver_id,
        external_session_id,
        parent_session_id: Some(source.session_id.clone()),
        title,
        status: SessionStatus::Idle,
        target: target.clone(),
        worktree_path: validated_worktree,
        model_override: params.model_override.clone(),
        harness_name: None,
        harness_role: None,
        workflow_run_id: None,
        workflow_stage_id: None,
        last_error: None,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let persisted = state
        .storage
        .create_session(
            &summary,
            &target,
            Some(&source.session_id),
            params.model_override.as_deref(),
        )
        .await?;

    state
        .orchestrator
        .record_parent_child_edge(
            &persisted.workspace_id,
            &source.session_id,
            &persisted.session_id,
        )
        .await?;

    if use_native_fork {
        state.orchestrator.mark_pending_fork(&session_id).await;
    } else {
        state
            .orchestrator
            .mark_pending_handover_fork(&session_id)
            .await;
    }

    let _ = state
        .events
        .publish_daemon_event(
            Some(&persisted.session_id),
            DaemonEvent::SessionUpdated {
                session: Box::new(persisted.clone()),
            },
        )
        .await;

    to_json_value(persisted)
}

// =========================================================================
// ヘルパー
// =========================================================================

fn stored_subscription_to_record(stored: StoredPushSubscription) -> PushSubscriptionRecord {
    PushSubscriptionRecord {
        subscription_id: stored.subscription_id,
        device_id: stored.device_id,
        endpoint_masked: mask_push_endpoint(&stored.endpoint),
        enabled_kinds: stored.enabled_kinds,
        created_at_ms: stored.created_at_ms,
        updated_at_ms: stored.updated_at_ms,
        last_success_at_ms: stored.last_success_at_ms,
        last_failure_reason: stored.last_failure_reason,
        consecutive_failures: stored.consecutive_failures,
    }
}

fn mask_push_endpoint(raw: &str) -> String {
    let hash = hex::encode(&Sha256::digest(raw.as_bytes())[..4]);
    match Url::parse(raw.trim()) {
        Ok(parsed) => match parsed.host_str() {
            Some(host) => match parsed.port() {
                Some(port) => format!("{}://{host}:{port}/***#{hash}", parsed.scheme()),
                None => format!("{}://{host}/***#{hash}", parsed.scheme()),
            },
            None => format!("[masked-endpoint]#{hash}"),
        },
        Err(_) => format!("[masked-endpoint]#{hash}"),
    }
}

fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, RpcError> {
    let value = params
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "params object is required"))?;
    serde_json::from_value(value)
        .map_err(|err| RpcError::new(ErrorCode::InvalidParams, format!("invalid params: {err}")))
}

fn parse_optional_params<T: DeserializeOwned + Default>(
    params: Option<Value>,
) -> Result<T, RpcError> {
    match params {
        None | Some(Value::Null) => Ok(T::default()),
        Some(value) => serde_json::from_value(value).map_err(|err| {
            RpcError::new(ErrorCode::InvalidParams, format!("invalid params: {err}"))
        }),
    }
}

fn to_json_value<T: Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("failed to serialize RPC result: {err}"),
        )
    })
}
