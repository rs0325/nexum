#![forbid(unsafe_code)]
//! M5 JSON-RPC 2.0 ハンドラ群（遠隔アクセス・Web Push / Webhook・セッション移植・異種ドライバーフォーク 全 16 メソッド）。

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use nexum_contracts::remote_pwa::rpc_methods;
use nexum_contracts::{
    AttentionKind, AuthLayer, DaemonEvent, ErrorCode, ExecutionTarget, ImportCandidateSummary,
    ImportContinuationMode, ImportDiscoverParams, ImportDiscoverResult, ImportExecuteParams,
    ImportExecuteResult, ImportPreviewParams, ImportedSessionRecord, ProviderAuthScheme,
    PushSubscribeParams, PushSubscriptionListResult, PushSubscriptionRecord,
    PushSubscriptionSummary, PushTestParams, PushUnsubscribeParams, PushUnsubscribeResult,
    PushVapidPublicKeyResult, PushWebhookDeleteParams, PushWebhookDeleteResult,
    PushWebhookListResult, PushWebhookUpsertParams, RemoteAccessStatusResult,
    RemoteDeviceListResult, RemoteDeviceRevokeParams, RemoteDeviceRevokeResult,
    RemotePairingStartParams, SessionForkParams, SessionStatus, SessionSummary, WorkspaceRecord,
};
use nexum_core::id::{new_id, unix_time_ms};
use nexum_core::importer::{
    DiscoverContext, ImportError, ImportedSessionBundle, normalize_reasoning_effort_hint,
    sanitize_model_hint,
};
use nexum_core::presets::load_builtin_external_agents;
use nexum_core::security::{mask_webhook_url, validate_confined_workdir, validate_workspace_root};
use nexum_drivers::worktree::GitTopology;
use nexum_harness::config::HarnessRepository;
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_importer::{
    PER_SOURCE_DISCOVER_CAP, conversation_to_fts_entries, turns_to_normalized_events,
};
use nexum_storage::{
    StorageError, StoredPushSubscription, UpsertPushSubscription, UpsertPushWebhook,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::AppState;
use crate::auth::{self, AuthContext};
use crate::fs_browser::validate_raw_browse_path;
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
        rpc_methods::PUSH_VAPID_PUBLIC_KEY => Some(handle_push_vapid_public_key(state).await),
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
            Ok(p) => handle_import_preview(state, p).await,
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

    let existing_origins = auth::collect_allowed_remote_origins(state).await;
    let ts_state = detect_tailscale_serve_state(state.bound_port).await;
    let (detected_rp_origins, recommended_tailscale_command) =
        resolve_remote_access_origins_and_command(
            existing_origins,
            state.bound_port,
            ts_state.as_ref(),
        );

    to_json_value(RemoteAccessStatusResult {
        auth_mode: auth_ctx.auth_mode(),
        current_device_id: auth_ctx.device_id().map(str::to_owned),
        active_device_count,
        recommended_tailscale_command,
        detected_rp_origins,
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
struct TailscaleServeInspection {
    matching_https_ports: BTreeSet<u16>,
    occupied_ports: BTreeSet<u16>,
    other_target_https_ports: BTreeSet<u16>,
}

#[derive(Debug, PartialEq, Eq)]
struct TailscaleServeState {
    dns_name: String,
    inspection: TailscaleServeInspection,
}

/// ローカル OS の `tailscale status --json` と `tailscale serve status --json` を短タイムアウトで検出し、
/// 自端末の `Self.DNSName` と Serve 転送先ポート解析結果を返す（未導入・タイムアウト・失敗時は `None`）。
async fn detect_tailscale_serve_state(bound_port: u16) -> Option<TailscaleServeState> {
    for cli in [
        "tailscale",
        #[cfg(target_os = "macos")]
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        #[cfg(target_os = "macos")]
        "/opt/homebrew/bin/tailscale",
        #[cfg(target_os = "macos")]
        "/usr/local/bin/tailscale",
        #[cfg(windows)]
        r"C:\Program Files\Tailscale\tailscale.exe",
    ] {
        let Some(status) = tailscale_json(cli, &["status", "--json"]).await else {
            continue;
        };
        let Some(dns) = status.pointer("/Self/DNSName").and_then(Value::as_str) else {
            continue;
        };
        let dns = dns.trim().trim_end_matches('.').to_ascii_lowercase();
        if dns.is_empty() {
            continue;
        }
        let serve = tailscale_json(cli, &["serve", "status", "--json"]).await?;
        let inspection = inspect_tailscale_serve(&dns, &serve, bound_port);
        return Some(TailscaleServeState {
            dns_name: dns,
            inspection,
        });
    }
    None
}

fn inspect_tailscale_serve(
    dns_name: &str,
    serve: &Value,
    bound_port: u16,
) -> TailscaleServeInspection {
    let dns_lower = dns_name.trim().trim_end_matches('.').to_ascii_lowercase();
    let mut inspection = TailscaleServeInspection::default();
    let mut all_self_https_ports = BTreeSet::new();

    inspect_serve_section(
        &dns_lower,
        serve,
        bound_port,
        &mut inspection,
        &mut all_self_https_ports,
    );

    if let Some(foreground) = serve.get("Foreground").and_then(Value::as_object) {
        for section in foreground.values() {
            inspect_serve_section(
                &dns_lower,
                section,
                bound_port,
                &mut inspection,
                &mut all_self_https_ports,
            );
        }
    }

    for port in all_self_https_ports {
        if !inspection.matching_https_ports.contains(&port) {
            inspection.other_target_https_ports.insert(port);
        }
    }

    inspection
}

fn inspect_serve_section(
    dns_lower: &str,
    section: &Value,
    bound_port: u16,
    inspection: &mut TailscaleServeInspection,
    all_self_https_ports: &mut BTreeSet<u16>,
) {
    let mut http_only_ports = BTreeSet::new();

    if let Some(tcp) = section.get("TCP").and_then(Value::as_object) {
        for (port_str, config) in tcp {
            let Ok(port) = port_str.parse::<u16>() else {
                continue;
            };
            if port == 0 {
                continue;
            }
            inspection.occupied_ports.insert(port);
            let is_https = config.get("HTTPS").and_then(Value::as_bool) == Some(true);
            let is_http = config.get("HTTP").and_then(Value::as_bool) == Some(true);
            if is_https {
                all_self_https_ports.insert(port);
            } else if is_http {
                http_only_ports.insert(port);
            }
        }
    }

    if let Some(web) = section.get("Web").and_then(Value::as_object) {
        for (host_port, web_cfg) in web {
            let Some((host, port)) = parse_serve_host_port(host_port) else {
                continue;
            };
            inspection.occupied_ports.insert(port);
            if host != dns_lower || http_only_ports.contains(&port) {
                continue;
            }
            all_self_https_ports.insert(port);

            let proxy = web_cfg
                .get("Handlers")
                .and_then(|handlers| handlers.get("/"))
                .and_then(|root| root.get("Proxy"))
                .and_then(Value::as_str);
            if proxy.is_some_and(|p| proxy_targets_loopback_port(p, bound_port)) {
                inspection.matching_https_ports.insert(port);
            }
        }
    }
}

fn parse_serve_host_port(host_port: &str) -> Option<(String, u16)> {
    let trimmed = host_port.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = Url::parse(&format!("https://{trimmed}")).ok()?;
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let port = url.port_or_known_default()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host, port))
}

fn proxy_targets_loopback_port(proxy: &str, expected_port: u16) -> bool {
    let Ok(url) = Url::parse(proxy.trim()) else {
        return false;
    };
    if url.scheme() != "http"
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let is_loopback = match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(v4)) => v4.is_loopback(),
        Some(url::Host::Ipv6(v6)) => v6.is_loopback(),
        None => false,
    };
    is_loopback && url.port_or_known_default() == Some(expected_port)
}

fn format_https_origin(dns_name: &str, port: u16) -> Option<String> {
    let candidate = if port == 443 {
        format!("https://{dns_name}")
    } else {
        format!("https://{dns_name}:{port}")
    };
    remote_auth::validate_rp_origin(&candidate)
        .ok()
        .map(|normalized| normalized.origin)
}

fn is_unmatched_self_dns_origin(
    origin: &str,
    dns_name: &str,
    inspection: &TailscaleServeInspection,
) -> bool {
    let Ok(url) = Url::parse(origin) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if !host.trim_end_matches('.').eq_ignore_ascii_case(dns_name) {
        return false;
    }
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    !inspection.matching_https_ports.contains(&port)
}

fn pick_recommended_https_port(inspection: &TailscaleServeInspection) -> u16 {
    if inspection.matching_https_ports.contains(&443) {
        return 443;
    }
    if let Some(&port) = inspection.matching_https_ports.iter().next() {
        return port;
    }
    if !inspection.occupied_ports.contains(&443) {
        return 443;
    }
    [8443u16, 10000u16]
        .into_iter()
        .chain(8444u16..=u16::MAX)
        .find(|port| !inspection.occupied_ports.contains(port))
        .unwrap_or(8443)
}

fn format_recommended_tailscale_command(
    bound_port: u16,
    inspection: Option<&TailscaleServeInspection>,
) -> String {
    let https_port = inspection.map(pick_recommended_https_port).unwrap_or(443);
    if https_port == 443 {
        format!("tailscale serve --bg http://127.0.0.1:{bound_port}")
    } else {
        format!("tailscale serve --bg --https={https_port} http://127.0.0.1:{bound_port}")
    }
}

fn resolve_remote_access_origins_and_command(
    existing_origins: Vec<String>,
    bound_port: u16,
    ts_state: Option<&TailscaleServeState>,
) -> (Vec<String>, String) {
    let mut origins: BTreeSet<String> = existing_origins.into_iter().collect();
    if let Some(ts) = ts_state {
        origins
            .retain(|origin| !is_unmatched_self_dns_origin(origin, &ts.dns_name, &ts.inspection));
        for &port in &ts.inspection.matching_https_ports {
            if let Some(origin) = format_https_origin(&ts.dns_name, port) {
                origins.insert(origin);
            }
        }
    }
    let command =
        format_recommended_tailscale_command(bound_port, ts_state.map(|ts| &ts.inspection));
    (origins.into_iter().collect(), command)
}

fn check_tailscale_pairing_conflict(
    normalized: &remote_auth::NormalizedRpOrigin,
    ts_state: Option<&TailscaleServeState>,
) -> Result<(), RpcError> {
    let Some(ts) = ts_state else {
        return Ok(());
    };
    if !normalized.rp_id.eq_ignore_ascii_case(&ts.dns_name) {
        return Ok(());
    }
    let port = Url::parse(&normalized.origin)
        .ok()
        .and_then(|url| url.port_or_known_default())
        .unwrap_or(443);
    if ts.inspection.other_target_https_ports.contains(&port) {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!(
                "rp_origin '{}' is routed to another local service by Tailscale Serve",
                normalized.origin
            ),
        ));
    }
    Ok(())
}

async fn tailscale_json(cli: &str, args: &[&str]) -> Option<Value> {
    let mut cmd = tokio::process::Command::new(cli);
    cmd.args(args)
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

    serde_json::from_slice(&output.stdout).ok()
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
    let ts_state = detect_tailscale_serve_state(state.bound_port).await;
    check_tailscale_pairing_conflict(&normalized, ts_state.as_ref())?;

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

async fn handle_push_vapid_public_key(state: &Arc<AppState>) -> Result<Value, RpcError> {
    let public_key_b64url = state
        .push_service
        .ensure_public_key_b64url()
        .await?
        .to_owned();
    to_json_value(PushVapidPublicKeyResult { public_key_b64url })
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

const PLAN_CLI_PRIORITY: &[&str] = &[
    "claude-cli",
    "acp:codex",
    "acp:gemini",
    "acp:agy",
    "acp:opencode",
];

struct WorkspaceMatchPreview {
    resolved_workspace_root: Option<String>,
    matched_workspace_id: Option<String>,
    matched_workspace_name: Option<String>,
    workspace_will_be_created: bool,
    resolved_worktree_path: Option<String>,
}

fn first_valid_dir_hint<'a>(candidates: &[Option<&'a str>]) -> Option<&'a str> {
    for raw in candidates.iter().copied().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if validate_raw_browse_path(trimmed).is_ok() && Path::new(trimmed).is_dir() {
            return Some(trimmed);
        }
    }
    None
}

async fn resolve_topology_cached(
    state: &Arc<AppState>,
    hint: &str,
    cache: &mut HashMap<String, Option<GitTopology>>,
) -> Option<GitTopology> {
    if let Some(cached) = cache.get(hint) {
        return cached.clone();
    }
    if validate_raw_browse_path(hint).is_err() {
        cache.insert(hint.to_owned(), None);
        return None;
    }
    let path = Path::new(hint);
    let resolved = if path.is_dir() {
        state.worktrees.resolve_git_topology(path).await.ok()
    } else {
        None
    };
    cache.insert(hint.to_owned(), resolved.clone());
    resolved
}

fn find_matching_workspace<'a>(
    candidate_path: &Path,
    candidate_is_git_repo: bool,
    workspaces: &'a [WorkspaceRecord],
) -> Option<&'a WorkspaceRecord> {
    if let Some(exact) = workspaces
        .iter()
        .find(|ws| paths_equal(candidate_path, Path::new(&ws.root_path)))
    {
        return Some(exact);
    }
    if candidate_is_git_repo {
        return None;
    }
    workspaces
        .iter()
        .filter(|ws| !ws.is_git_repo && path_is_within(candidate_path, Path::new(&ws.root_path)))
        .max_by_key(|ws| ws.root_path.len())
}

async fn predict_workspace_match(
    state: &Arc<AppState>,
    hint: Option<&str>,
    workspaces: &[WorkspaceRecord],
    topo_cache: &mut HashMap<String, Option<GitTopology>>,
) -> WorkspaceMatchPreview {
    let empty = WorkspaceMatchPreview {
        resolved_workspace_root: None,
        matched_workspace_id: None,
        matched_workspace_name: None,
        workspace_will_be_created: false,
        resolved_worktree_path: None,
    };
    let Some(raw_hint) = hint.map(str::trim).filter(|s| !s.is_empty()) else {
        return empty;
    };
    if !topo_cache.contains_key(raw_hint)
        && (validate_raw_browse_path(raw_hint).is_err() || !Path::new(raw_hint).is_dir())
    {
        return empty;
    }

    if let Some(topo) = resolve_topology_cached(state, raw_hint, topo_cache).await {
        let wt_str = topo
            .worktree_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        if let Some(ws) =
            find_matching_workspace(&topo.main_repo_root, topo.is_git_repo, workspaces)
        {
            return WorkspaceMatchPreview {
                resolved_workspace_root: Some(ws.root_path.clone()),
                matched_workspace_id: Some(ws.workspace_id.clone()),
                matched_workspace_name: Some(ws.name.clone()),
                workspace_will_be_created: false,
                resolved_worktree_path: wt_str,
            };
        }
        if topo.main_repo_root.is_dir() {
            return WorkspaceMatchPreview {
                resolved_workspace_root: Some(topo.main_repo_root.to_string_lossy().into_owned()),
                matched_workspace_id: None,
                matched_workspace_name: None,
                workspace_will_be_created: true,
                resolved_worktree_path: wt_str,
            };
        }
    }

    if let Some(ws) = find_matching_workspace(Path::new(raw_hint), false, workspaces) {
        return WorkspaceMatchPreview {
            resolved_workspace_root: Some(ws.root_path.clone()),
            matched_workspace_id: Some(ws.workspace_id.clone()),
            matched_workspace_name: Some(ws.name.clone()),
            workspace_will_be_created: false,
            resolved_worktree_path: None,
        };
    }

    empty
}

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

    let workspaces = state.storage.list_workspaces().await?;
    let registered_workspace_roots: Vec<PathBuf> = workspaces
        .iter()
        .map(|ws| PathBuf::from(&ws.root_path))
        .collect();
    let explicit_roots: Vec<PathBuf> = custom_path.into_iter().collect();

    let registry = Arc::clone(&state.importer_registry);
    let discovered = tokio::task::spawn_blocking(move || {
        let ctx = DiscoverContext {
            explicit_roots,
            registered_workspace_roots,
            per_source_limit: PER_SOURCE_DISCOVER_CAP,
        };
        registry.discover_candidates_with_context(source_kinds.as_deref(), &ctx, limit)
    })
    .await
    .map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("import discover task failed: {err}"),
        )
    })?;

    let imported = state.storage.list_imported_sessions(None).await?;
    let imported_map: HashMap<String, String> = imported
        .into_iter()
        .map(|rec| (rec.source_session_key, rec.session_id))
        .collect();

    let mut topo_cache: HashMap<String, Option<GitTopology>> = HashMap::new();
    // 各候補の有効ディレクトリヒントを初回走査で 1 回だけ解決し、重複検証を避けつつ並列（最大 8 同時実行）で事前解決する
    let mut resolved_hints: Vec<Option<String>> = Vec::with_capacity(discovered.len());
    let mut unique_hints: Vec<String> = Vec::new();
    let mut seen_hints: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in &discovered {
        let resolved_hint = first_valid_dir_hint(&[
            item.worktree_path_hint.as_deref(),
            item.file.cwd_hint.as_deref(),
        ])
        .map(str::to_owned);
        if let Some(ref hint) = resolved_hint
            && seen_hints.insert(hint.clone())
        {
            unique_hints.push(hint.clone());
        }
        resolved_hints.push(resolved_hint);
    }
    if !unique_hints.is_empty() {
        let sem = Arc::new(tokio::sync::Semaphore::new(8));
        let mut join_set = tokio::task::JoinSet::new();
        for hint in unique_hints {
            let state_cl = Arc::clone(state);
            let sem_cl = Arc::clone(&sem);
            join_set.spawn(async move {
                let Ok(_permit) = sem_cl.acquire_owned().await else {
                    return (hint, None);
                };
                let resolved = state_cl
                    .worktrees
                    .resolve_git_topology(Path::new(&hint))
                    .await
                    .ok();
                (hint, resolved)
            });
        }
        while let Some(joined) = join_set.join_next().await {
            if let Ok((hint, resolved)) = joined {
                topo_cache.insert(hint, resolved);
            }
        }
    }
    let mut candidates = Vec::with_capacity(discovered.len());

    for (item, hint) in discovered.into_iter().zip(resolved_hints) {
        let ws_match =
            predict_workspace_match(state, hint.as_deref(), &workspaces, &mut topo_cache).await;
        let existing_session_id = imported_map.get(&item.file.source_session_key).cloned();
        let already_imported = existing_session_id.is_some();

        candidates.push(ImportCandidateSummary {
            source_kind: item.file.source_kind,
            source_path: item.file.path.to_string_lossy().into_owned(),
            source_display_hint: item.file.source_display_hint,
            source_session_key: item.file.source_session_key,
            title: item.file.title,
            cwd_hint: item.file.cwd_hint,
            worktree_path_hint: item.worktree_path_hint.or(ws_match.resolved_worktree_path),
            source_provider_hint: item.source_provider_hint,
            resolved_workspace_root: ws_match.resolved_workspace_root,
            matched_workspace_id: ws_match.matched_workspace_id,
            matched_workspace_name: ws_match.matched_workspace_name,
            workspace_will_be_created: ws_match.workspace_will_be_created,
            file_size_bytes: item.file.file_size_bytes,
            modified_at_ms: item.file.modified_at_ms,
            already_imported,
            existing_session_id,
            native_resume_available: item.native_resume_available,
            native_resume_driver_id: item.native_resume_driver_id,
        });
    }

    to_json_value(ImportDiscoverResult { candidates })
}

async fn handle_import_preview(
    state: &Arc<AppState>,
    params: ImportPreviewParams,
) -> Result<Value, RpcError> {
    let source_kind = params.source_kind;
    let source_path = PathBuf::from(params.source_path.trim());
    let source_session_key = params.source_session_key;

    let registry = Arc::clone(&state.importer_registry);
    let mut preview = tokio::task::spawn_blocking(move || {
        registry.preview_session(source_kind, &source_path, source_session_key.as_deref())
    })
    .await
    .map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("import preview task failed: {err}"),
        )
    })??;

    let workspaces = state.storage.list_workspaces().await?;
    let mut topo_cache = HashMap::new();
    let hint = first_valid_dir_hint(&[
        preview.worktree_path_hint.as_deref(),
        preview.cwd_hint.as_deref(),
    ]);
    let ws_match = predict_workspace_match(state, hint, &workspaces, &mut topo_cache).await;
    preview.resolved_workspace_root = ws_match.resolved_workspace_root;
    preview.matched_workspace_id = ws_match.matched_workspace_id;
    preview.matched_workspace_name = ws_match.matched_workspace_name;
    preview.workspace_will_be_created = ws_match.workspace_will_be_created;
    if preview.worktree_path_hint.is_none() {
        preview.worktree_path_hint = ws_match.resolved_worktree_path;
    }

    to_json_value(preview)
}

struct ResolvedImportWorkspace {
    workspace: WorkspaceRecord,
    workspace_created: bool,
    worktree_path: Option<String>,
    working_dir: String,
}

async fn resolve_or_create_import_workspace(
    state: &Arc<AppState>,
    params: &ImportExecuteParams,
    bundle: &ImportedSessionBundle,
) -> Result<ResolvedImportWorkspace, RpcError> {
    // 1. workspace_id 明示指定時（後方互換）
    if let Some(ws_id) = params
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let workspace = state.storage.get_workspace(ws_id).await?.ok_or_else(|| {
            RpcError::new(ErrorCode::NotFound, format!("workspace not found: {ws_id}"))
        })?;

        let mut worktree_path: Option<String> = None;
        let mut working_dir = workspace.root_path.clone();

        let hint = first_valid_dir_hint(&[
            bundle.worktree_path_hint.as_deref(),
            bundle.conversation.cwd_hint.as_deref(),
        ]);

        if let Some(raw_hint) = hint
            && let Ok(topo) = state
                .worktrees
                .resolve_git_topology(Path::new(raw_hint))
                .await
            && paths_equal(&topo.main_repo_root, Path::new(&workspace.root_path))
            && let Some(wt) = topo.worktree_path
        {
            let wt_str = wt.to_string_lossy().into_owned();
            working_dir = wt_str.clone();
            worktree_path = Some(wt_str);
        }

        return Ok(ResolvedImportWorkspace {
            workspace,
            workspace_created: false,
            worktree_path,
            working_dir,
        });
    }

    // 2. workspace_id 省略時:
    //    workspace_root_override が明示指定された場合は単独分岐で厳格検証し、
    //    未指定時のみ cwd_hint -> worktree_path_hint から実在ディレクトリを選択する。
    let explicit_override = params
        .workspace_root_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let target_path = if let Some(raw_override) = explicit_override {
        validate_raw_browse_path(raw_override)
            .map_err(|err| RpcError::new(ErrorCode::PathDenied, err.message))?;
        let override_path = PathBuf::from(raw_override);
        if !override_path.is_dir() {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                format!("workspace_root_override must be an existing directory: {raw_override}"),
            ));
        }
        override_path
    } else {
        let Some(hint_dir) = first_valid_dir_hint(&[
            bundle.conversation.cwd_hint.as_deref(),
            bundle.worktree_path_hint.as_deref(),
        ]) else {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "workspace_resolution_required: no existing workspace_root_override, cwd_hint, or worktree_path_hint found",
            ));
        };
        PathBuf::from(hint_dir)
    };

    let topology = state.worktrees.resolve_git_topology(&target_path).await?;
    let canonical_root = validate_workspace_root(&topology.main_repo_root)?;
    let root_path_str = canonical_root.to_string_lossy().into_owned();

    // cwd_hint がメインリポを指しつつ worktree_path_hint が別途外部リンクド worktree を持つ場合も保全する
    let mut linked_wt = topology.worktree_path;
    if linked_wt.is_none()
        && explicit_override.is_none()
        && let Some(wt_hint) = first_valid_dir_hint(&[bundle.worktree_path_hint.as_deref()])
        && let Ok(wt_topo) = state
            .worktrees
            .resolve_git_topology(Path::new(wt_hint))
            .await
        && paths_equal(&wt_topo.main_repo_root, &canonical_root)
    {
        linked_wt = wt_topo.worktree_path;
    }

    // 既存ワークスペースと照合（predict_workspace_match と同一基準）
    let existing_workspaces = state.storage.list_workspaces().await?;
    if let Some(ws) =
        find_matching_workspace(&canonical_root, topology.is_git_repo, &existing_workspaces)
            .cloned()
    {
        let wt_str = linked_wt.map(|p| p.to_string_lossy().into_owned());
        let working_dir = wt_str.clone().unwrap_or_else(|| ws.root_path.clone());
        return Ok(ResolvedImportWorkspace {
            workspace: ws,
            workspace_created: false,
            worktree_path: wt_str,
            working_dir,
        });
    }

    if !params.auto_create_workspace.unwrap_or(true) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "workspace_resolution_required: matching workspace not found and auto_create_workspace is disabled",
        ));
    }

    // 並列自動作成レース防止: ロック取得 → 二重チェック → 作成（Conflict 時は既存回収）
    let _create_guard = state.workspace_create_lock.lock().await;
    let rechecked_workspaces = state.storage.list_workspaces().await?;
    if let Some(ws) =
        find_matching_workspace(&canonical_root, topology.is_git_repo, &rechecked_workspaces)
            .cloned()
    {
        let wt_str = linked_wt.map(|p| p.to_string_lossy().into_owned());
        let working_dir = wt_str.clone().unwrap_or_else(|| ws.root_path.clone());
        return Ok(ResolvedImportWorkspace {
            workspace: ws,
            workspace_created: false,
            worktree_path: wt_str,
            working_dir,
        });
    }

    let name = canonical_root
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| root_path_str.clone());
    let now = unix_time_ms();
    let new_record = WorkspaceRecord {
        workspace_id: new_id("ws"),
        name,
        root_path: root_path_str.clone(),
        is_git_repo: topology.is_git_repo,
        dock_layout_json: None,
        sort_order: 0,
        is_collapsed: false,
        is_scratch: None,
        root_missing: None,
        created_at_ms: now,
        updated_at_ms: now,
    };

    let (workspace, workspace_created) = match state.storage.create_workspace(&new_record).await {
        Ok(persisted) => {
            let _ = state
                .events
                .publish_daemon_event(
                    None,
                    DaemonEvent::WorkspaceUpdated {
                        workspace: persisted.clone(),
                    },
                )
                .await;
            state
                .orchestrator
                .sync_workspace_roots_to_active_workers()
                .await;
            (persisted, true)
        }
        Err(StorageError::Conflict(_)) => {
            if let Some(recovered) = state
                .storage
                .get_workspace_by_root_path(&root_path_str)
                .await?
            {
                (recovered, false)
            } else {
                let list = state.storage.list_workspaces().await?;
                let recovered =
                    find_matching_workspace(&canonical_root, topology.is_git_repo, &list)
                        .cloned()
                        .ok_or_else(|| {
                            RpcError::new(
                                ErrorCode::Conflict,
                                format!("workspace conflict for root_path: {root_path_str}"),
                            )
                        })?;
                (recovered, false)
            }
        }
        Err(err) => return Err(err.into()),
    };

    let wt_str = linked_wt.map(|p| p.to_string_lossy().into_owned());
    let working_dir = wt_str
        .clone()
        .unwrap_or_else(|| workspace.root_path.clone());
    Ok(ResolvedImportWorkspace {
        workspace,
        workspace_created,
        worktree_path: wt_str,
        working_dir,
    })
}

fn map_provider_hint_to_driver_id(hint: &str) -> Option<&str> {
    let trimmed = hint.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "claude-cli" | "claude" | "claudeagent" | "claude-code" | "claude_code" => {
            Some("claude-cli")
        }
        "acp:codex" | "codex" | "codex-acp" => Some("acp:codex"),
        "acp:gemini" | "gemini" | "gemini-cli" | "gemini_cli" => Some("acp:gemini"),
        "acp:agy" | "antigravity" | "agy" | "antigravity-acp" => Some("acp:agy"),
        "acp:opencode" | "opencode" | "opencode-acp" => Some("acp:opencode"),
        _ => Some(trimmed),
    }
}

fn has_non_empty_provider_key(state: &Arc<AppState>, provider_id: &str) -> bool {
    state
        .secret_store
        .get_provider_key(provider_id)
        .ok()
        .flatten()
        .is_some_and(|s| !s.expose_secret().trim().is_empty())
}

fn is_loopback_endpoint(endpoint: &str) -> bool {
    Url::parse(endpoint.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host == "127.0.0.1"
                || host == "::1"
                || host == "[::1]"
        })
}

/// 指定プロバイダが接続設定で無効化されているかを判定する。
fn is_provider_disabled(state: &Arc<AppState>, provider_id: &str) -> bool {
    state
        .disabled_providers
        .read()
        .map(|guard| guard.contains(provider_id))
        .unwrap_or(false)
}

/// `state.provider_endpoint_overrides` → ハーネス `primary.endpoint` → プリセット既定の優先順で実効エンドポイントを解決する。
fn effective_provider_endpoint(
    state: &Arc<AppState>,
    provider: &nexum_contracts::ProviderPresetDescriptor,
    primary_endpoint: Option<&str>,
) -> Option<String> {
    let override_ep = state
        .provider_endpoint_overrides
        .read()
        .ok()
        .and_then(|guard| guard.get(&provider.provider_id).cloned())
        .filter(|s| !s.trim().is_empty());
    override_ep
        .or_else(|| {
            primary_endpoint
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            provider
                .default_endpoint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
}

/// 指定プロバイダが内蔵ハーネスから実行可能（有効化済みかつキー設定済み、または `default` ハーネス `primary` で明示指定されたループバック `NoneLocalOnly`）かを判定する。
fn is_harness_provider_usable(
    state: &Arc<AppState>,
    workspace_root: &str,
    provider: &nexum_contracts::ProviderPresetDescriptor,
) -> bool {
    if is_provider_disabled(state, &provider.provider_id) {
        return false;
    }
    match provider.auth_scheme {
        ProviderAuthScheme::KeyringApiKey | ProviderAuthScheme::CloudIam => {
            has_non_empty_provider_key(state, &provider.provider_id)
        }
        ProviderAuthScheme::NoneLocalOnly => {
            let Ok(loaded) =
                HarnessRepository::new(Some(PathBuf::from(workspace_root))).get("default")
            else {
                return false;
            };
            let primary = &loaded.config.models.primary;
            if primary.provider_id != provider.provider_id {
                return false;
            }
            effective_provider_endpoint(state, provider, primary.endpoint.as_deref())
                .as_deref()
                .is_some_and(is_loopback_endpoint)
        }
    }
}

/// モデルヒントが設定済み内蔵ハーネスプロバイダで実行可能なら `provider_id::model_id` 形式で返す。
fn resolve_harness_model_hint(
    state: &Arc<AppState>,
    workspace_root: &str,
    model_id: &str,
) -> Option<String> {
    let sanitized = sanitize_model_hint(model_id)?;
    if let Some((provider_id, inner_model)) = sanitized.split_once("::") {
        let provider_id = provider_id.trim();
        let inner_model = sanitize_model_hint(inner_model.trim())?;
        if provider_id.is_empty() || is_provider_disabled(state, provider_id) {
            return None;
        }
        let provider = state
            .providers
            .iter()
            .find(|p| p.provider_id == provider_id)?;
        return is_harness_provider_usable(state, workspace_root, provider)
            .then(|| format!("{provider_id}::{inner_model}"));
    }

    for provider in &state.providers {
        if !is_harness_provider_usable(state, workspace_root, provider) {
            continue;
        }
        if let Some(matched) = provider
            .models
            .iter()
            .find(|m| m.model_id.eq_ignore_ascii_case(&sanitized))
        {
            return Some(format!("{}::{}", provider.provider_id, matched.model_id));
        }
    }
    None
}

/// プレフィックスを剥がした裸のモデル ID が指定ドライバーのモデル体系に適合するかを判定する。
fn matches_bare_model_for_driver(bare_model: &str, driver_id: &str) -> bool {
    if load_builtin_external_agents()
        .iter()
        .find(|preset| preset.id == driver_id)
        .is_some_and(|preset| {
            preset
                .models
                .iter()
                .any(|m| m.model_id.eq_ignore_ascii_case(bare_model))
        })
    {
        return true;
    }

    let lower = bare_model.to_ascii_lowercase();
    match driver_id {
        "acp:codex" => {
            lower.starts_with("gpt-")
                || matches!(lower.as_str(), "o1" | "o3" | "o4")
                || lower.starts_with("o1-")
                || lower.starts_with("o3-")
                || lower.starts_with("o4-")
                || lower.starts_with("codex")
        }
        "claude-cli" => {
            lower.starts_with("claude-") || matches!(lower.as_str(), "opus" | "sonnet" | "haiku")
        }
        "acp:gemini" => lower.starts_with("gemini-"),
        "acp:agy" => {
            lower.starts_with("gemini-")
                || lower.starts_with("claude-")
                || lower.starts_with("gpt-")
                || lower.starts_with("antigravity")
        }
        _ => false,
    }
}

/// ターゲットドライバー向けにモデル ID を検証・正規化して返す（非互換・未設定・無効化時は `None`）。
fn adapt_model_for_driver(
    state: &Arc<AppState>,
    workspace_root: &str,
    model_id: &str,
    driver_id: &str,
) -> Option<String> {
    let sanitized = sanitize_model_hint(model_id)?;

    if driver_id == BUILTIN_HARNESS_DRIVER_ID {
        return resolve_harness_model_hint(state, workspace_root, &sanitized);
    }

    if driver_id == "acp:opencode" {
        return Some(sanitized);
    }

    let is_prefix_allowed = |prefix: &str| -> bool {
        match driver_id {
            "acp:codex" => matches!(prefix, "openai" | "codex"),
            "claude-cli" => matches!(prefix, "anthropic" | "claude"),
            "acp:gemini" => matches!(prefix, "gemini" | "google"),
            "acp:agy" => matches!(
                prefix,
                "gemini" | "google" | "anthropic" | "claude" | "openai"
            ),
            _ => false,
        }
    };

    if let Some((prefix, inner)) = sanitized.split_once("::") {
        let prefix_lower = prefix.trim().to_ascii_lowercase();
        let inner_sanitized = sanitize_model_hint(inner.trim())?;
        if is_prefix_allowed(&prefix_lower)
            && matches_bare_model_for_driver(&inner_sanitized, driver_id)
        {
            return Some(inner_sanitized);
        }
        return None;
    }

    if let Some((prefix, inner)) = sanitized.split_once('/') {
        let prefix_lower = prefix.trim().to_ascii_lowercase();
        if let Some(inner_sanitized) = sanitize_model_hint(inner.trim())
            && is_prefix_allowed(&prefix_lower)
            && matches_bare_model_for_driver(&inner_sanitized, driver_id)
        {
            return Some(inner_sanitized);
        }
        return None;
    }

    matches_bare_model_for_driver(&sanitized, driver_id).then_some(sanitized)
}

/// 内蔵ハーネスが「明示設定済み API キー」または「default ハーネスのループバック NoneLocalOnly」を
/// 満たす場合のみ `Some(model_override)` を返す（未設定・無効化時は絶対に `None`）。
fn resolve_configured_harness_override(
    state: &Arc<AppState>,
    workspace_root: &str,
) -> Option<Option<String>> {
    if !state.drivers.is_enabled(BUILTIN_HARNESS_DRIVER_ID)
        || !state.drivers.contains(BUILTIN_HARNESS_DRIVER_ID)
    {
        return None;
    }

    // 1. ワークスペースの default ハーネスの primary ルートを検査
    if let Ok(loaded) = HarnessRepository::new(Some(PathBuf::from(workspace_root))).get("default") {
        let primary = &loaded.config.models.primary;
        if let Some(provider) = state
            .providers
            .iter()
            .find(|p| p.provider_id == primary.provider_id)
            && is_harness_provider_usable(state, workspace_root, provider)
        {
            return Some(None);
        }
    }

    // 2. 他プロバイダに明示登録された API キーがあればその既定モデルで選択
    for provider in &state.providers {
        if !is_provider_disabled(state, &provider.provider_id)
            && matches!(
                provider.auth_scheme,
                ProviderAuthScheme::KeyringApiKey | ProviderAuthScheme::CloudIam
            )
            && has_non_empty_provider_key(state, &provider.provider_id)
        {
            let Some(first_model) = provider.models.first() else {
                continue;
            };
            return Some(Some(format!(
                "{}::{}",
                provider.provider_id, first_model.model_id
            )));
        }
    }

    None
}

struct ContinuationSelection {
    continuation_mode: ImportContinuationMode,
    driver_id: String,
    external_session_id: Option<String>,
    native_resume_driver_id: Option<String>,
    model_override: Option<String>,
    reasoning_effort: Option<String>,
    enable_self_handover: bool,
}

async fn select_import_continuation(
    state: &Arc<AppState>,
    params: &ImportExecuteParams,
    bundle: &ImportedSessionBundle,
    workspace_root: &str,
    has_messages: bool,
) -> ContinuationSelection {
    let conversation = &bundle.conversation;
    let sanitized_model = bundle.model_hint.as_deref().and_then(sanitize_model_hint);
    let inherited_effort = bundle
        .reasoning_effort_hint
        .as_deref()
        .and_then(normalize_reasoning_effort_hint);
    let mapped_source_driver = bundle
        .source_provider_hint
        .as_deref()
        .and_then(map_provider_hint_to_driver_id);

    let inherit_model_for_plan_cli = |driver_id: &str| -> Option<String> {
        let model = sanitized_model.as_deref()?;
        adapt_model_for_driver(state, workspace_root, model, driver_id).or_else(|| {
            (mapped_source_driver == Some(driver_id) && !model.contains("::"))
                .then(|| model.to_owned())
        })
    };

    // Mode A: NativeResume（対応ドライバー有効化済み・登録済みかつ check_availability().available == true）
    if params.bind_native_resume.unwrap_or(true)
        && conversation.native_resume_supported
        && let Some(native_drv_id) = conversation.native_resume_driver_id.as_deref()
        && let Some(upstream_id) = conversation
            .upstream_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && state.drivers.is_enabled(native_drv_id)
        && let Some(driver) = state.drivers.get(native_drv_id)
        && driver.check_availability().await.available
    {
        let model_override = sanitized_model.as_deref().and_then(|model| {
            adapt_model_for_driver(state, workspace_root, model, native_drv_id)
                .or_else(|| (!model.contains("::")).then(|| model.to_owned()))
        });
        return ContinuationSelection {
            continuation_mode: ImportContinuationMode::NativeResume,
            driver_id: native_drv_id.to_owned(),
            external_session_id: Some(upstream_id.to_owned()),
            native_resume_driver_id: Some(native_drv_id.to_owned()),
            model_override,
            reasoning_effort: inherited_effort,
            enable_self_handover: false,
        };
    }

    // Mode B: DirectHandover（認証二層境界を厳守した決定論的ドライバー選定）
    // 1. 元プロバイダ親和の PlanCli
    if let Some(preferred_id) = mapped_source_driver
        && state.drivers.is_enabled(preferred_id)
        && let Some(driver) = state.drivers.get(preferred_id)
        && driver.capabilities().auth_layer == AuthLayer::PlanCli
        && driver.check_availability().await.available
    {
        return ContinuationSelection {
            continuation_mode: ImportContinuationMode::DirectHandover,
            driver_id: preferred_id.to_owned(),
            external_session_id: None,
            native_resume_driver_id: None,
            model_override: inherit_model_for_plan_cli(preferred_id),
            reasoning_effort: inherited_effort,
            enable_self_handover: has_messages,
        };
    }

    // 2. 他の利用可能な PlanCli（既定優先順 → 登録順の残り）
    let descriptors = state.drivers.list_descriptors().await;
    for priority_id in PLAN_CLI_PRIORITY {
        if state.drivers.is_enabled(priority_id)
            && let Some(desc) = descriptors.iter().find(|d| d.driver_id == *priority_id)
            && desc.capabilities.auth_layer == AuthLayer::PlanCli
            && desc.availability.available
        {
            let model_override = inherit_model_for_plan_cli(&desc.driver_id);
            return ContinuationSelection {
                continuation_mode: ImportContinuationMode::DirectHandover,
                driver_id: desc.driver_id.clone(),
                external_session_id: None,
                native_resume_driver_id: None,
                model_override,
                reasoning_effort: inherited_effort,
                enable_self_handover: has_messages,
            };
        }
    }
    if let Some(desc) = descriptors.iter().find(|d| {
        state.drivers.is_enabled(&d.driver_id)
            && d.capabilities.auth_layer == AuthLayer::PlanCli
            && d.availability.available
    }) {
        let model_override = inherit_model_for_plan_cli(&desc.driver_id);
        return ContinuationSelection {
            continuation_mode: ImportContinuationMode::DirectHandover,
            driver_id: desc.driver_id.clone(),
            external_session_id: None,
            native_resume_driver_id: None,
            model_override,
            reasoning_effort: inherited_effort,
            enable_self_handover: has_messages,
        };
    }

    // 3. API キー設定済み（またはループバック NoneLocalOnly 設定済み）の nexum-harness
    if state.drivers.is_enabled(BUILTIN_HARNESS_DRIVER_ID)
        && state.drivers.contains(BUILTIN_HARNESS_DRIVER_ID)
    {
        if let Some(resolved_hint) = sanitized_model.as_deref().and_then(|m| {
            adapt_model_for_driver(state, workspace_root, m, BUILTIN_HARNESS_DRIVER_ID)
        }) {
            return ContinuationSelection {
                continuation_mode: ImportContinuationMode::DirectHandover,
                driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
                external_session_id: None,
                native_resume_driver_id: None,
                model_override: Some(resolved_hint),
                reasoning_effort: inherited_effort,
                enable_self_handover: has_messages,
            };
        }
        if let Some(model_override) = resolve_configured_harness_override(state, workspace_root) {
            return ContinuationSelection {
                continuation_mode: ImportContinuationMode::DirectHandover,
                driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
                external_session_id: None,
                native_resume_driver_id: None,
                model_override,
                reasoning_effort: inherited_effort,
                enable_self_handover: has_messages,
            };
        }
    }

    // 4. 拡張 ApiKeyOrIam ドライバー（nexum-harness 以外）またはテスト用 Mock ドライバー
    if let Some(desc) = descriptors.iter().find(|d| {
        d.driver_id != BUILTIN_HARNESS_DRIVER_ID
            && state.drivers.is_enabled(&d.driver_id)
            && matches!(
                d.capabilities.auth_layer,
                AuthLayer::ApiKeyOrIam | AuthLayer::Mock
            )
            && d.availability.available
    }) {
        let model_override = sanitized_model.as_deref().and_then(|m| {
            adapt_model_for_driver(state, workspace_root, m, &desc.driver_id).or_else(|| {
                (mapped_source_driver == Some(desc.driver_id.as_str()) && !m.contains("::"))
                    .then(|| m.to_owned())
            })
        });
        return ContinuationSelection {
            continuation_mode: ImportContinuationMode::DirectHandover,
            driver_id: desc.driver_id.clone(),
            external_session_id: None,
            native_resume_driver_id: None,
            model_override,
            reasoning_effort: inherited_effort,
            enable_self_handover: has_messages,
        };
    }

    // Mode C: ReadOnlyArchive（利用可能ドライバー 0 件）
    ContinuationSelection {
        continuation_mode: ImportContinuationMode::ReadOnlyArchive,
        driver_id: format!("import:{}", conversation.source_kind.as_str()),
        external_session_id: None,
        native_resume_driver_id: None,
        model_override: sanitized_model,
        reasoning_effort: inherited_effort,
        enable_self_handover: false,
    }
}

async fn handle_import_execute(
    state: &Arc<AppState>,
    params: ImportExecuteParams,
) -> Result<Value, RpcError> {
    let source_kind = params.source_kind;
    let source_path = PathBuf::from(params.source_path.trim());
    let source_session_key = params.source_session_key.clone();
    let registry = Arc::clone(&state.importer_registry);
    let bundle = tokio::task::spawn_blocking(move || {
        registry.parse_session(source_kind, &source_path, source_session_key.as_deref())
    })
    .await
    .map_err(|err| {
        RpcError::new(
            ErrorCode::InternalError,
            format!("import execute task failed: {err}"),
        )
    })??;

    let resolved_ws = resolve_or_create_import_workspace(state, &params, &bundle).await?;
    let workspace = resolved_ws.workspace;

    if state
        .storage
        .find_imported_session_by_key(
            &workspace.workspace_id,
            &bundle.conversation.source_session_key,
        )
        .await?
        .is_some()
    {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            format!(
                "session '{}' is already imported into workspace '{}'",
                bundle.conversation.source_session_key, workspace.workspace_id
            ),
        ));
    }

    let fts_entries = conversation_to_fts_entries(&bundle.conversation);
    let selection = select_import_continuation(
        state,
        &params,
        &bundle,
        &workspace.root_path,
        !fts_entries.is_empty(),
    )
    .await;

    let conversation = bundle.conversation;
    let bind_native = selection.continuation_mode == ImportContinuationMode::NativeResume;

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
            selection.external_session_id.as_deref()
        } else {
            None
        },
    );

    let imported_turn_count = u32::try_from(conversation.turns.len()).unwrap_or(u32::MAX);
    let imported_message_count = u32::try_from(fts_entries.len()).unwrap_or(u32::MAX);
    let imported_event_count = u32::try_from(normalized_events.len()).unwrap_or(u32::MAX);

    let session = SessionSummary {
        session_id: session_id.clone(),
        workspace_id: workspace.workspace_id.clone(),
        driver_id: selection.driver_id,
        external_session_id: selection.external_session_id,
        parent_session_id: None,
        title,
        status: SessionStatus::Idle,
        target: ExecutionTarget::Local {
            working_dir: resolved_ws.working_dir,
        },
        worktree_path: resolved_ws.worktree_path,
        model_override: selection.model_override,
        reasoning_effort: selection.reasoning_effort,
        permission_mode: None,
        project_id: None,
        sort_order: 0,
        project_sort_order: 0,
        completed_at_ms: None,
        last_turn_started_at_ms: None,
        last_output_at_ms: None,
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
        native_resume_driver_id: selection.native_resume_driver_id,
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
            selection.continuation_mode,
            bundle.source_provider_hint,
            selection.enable_self_handover,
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
        workspace_created: resolved_ws.workspace_created,
        continuation_mode: selection.continuation_mode,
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

    if !state.drivers.is_enabled(&params.target_driver_id) {
        return Err(RpcError::new(
            ErrorCode::DriverUnavailable,
            format!(
                "target driver '{}' is disabled in provider connection settings",
                params.target_driver_id
            ),
        ));
    }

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

    let effective_model_override = match params.model_override.as_deref() {
        Some(raw) => {
            if raw.chars().any(char::is_control) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "model_override must not contain control characters",
                ));
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                source.model_override.as_deref().and_then(|source_model| {
                    let sanitized = sanitize_model_hint(source_model)?;
                    if params.target_driver_id == source.driver_id {
                        Some(sanitized)
                    } else {
                        adapt_model_for_driver(
                            state,
                            &workspace.root_path,
                            &sanitized,
                            &params.target_driver_id,
                        )
                    }
                })
            } else {
                let Some(sanitized) = sanitize_model_hint(trimmed) else {
                    return Err(RpcError::new(
                        ErrorCode::InvalidParams,
                        "invalid model_override: must be non-empty, <= 128 bytes, not start with '-', and contain only safe characters",
                    ));
                };
                Some(sanitized)
            }
        }
        None => source.model_override.as_deref().and_then(|source_model| {
            let sanitized = sanitize_model_hint(source_model)?;
            if params.target_driver_id == source.driver_id {
                Some(sanitized)
            } else {
                adapt_model_for_driver(
                    state,
                    &workspace.root_path,
                    &sanitized,
                    &params.target_driver_id,
                )
            }
        }),
    };

    let effective_reasoning_effort = match params.reasoning_effort.as_deref() {
        Some(raw) => {
            if raw.chars().any(char::is_control) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "reasoning_effort must not contain control characters",
                ));
            }
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "default" | "auto" | "none"
                )
            {
                None
            } else if let Some(norm) = normalize_reasoning_effort_hint(trimmed) {
                Some(norm)
            } else {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    format!("unsupported reasoning_effort: {trimmed}"),
                ));
            }
        }
        None => source
            .reasoning_effort
            .as_deref()
            .and_then(normalize_reasoning_effort_hint),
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
        model_override: effective_model_override.clone(),
        reasoning_effort: effective_reasoning_effort,
        permission_mode: None,
        project_id: None,
        sort_order: 0,
        project_sort_order: 0,
        completed_at_ms: None,
        last_turn_started_at_ms: None,
        last_output_at_ms: None,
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
            effective_model_override.as_deref(),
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

#[cfg(test)]
mod tailscale_serve_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn other_app_on_443_does_not_synthesize_origin_and_recommends_8443() {
        let serve = json!({
            "TCP": {
                "443": { "HTTPS": true }
            },
            "Web": {
                "my-host.tailnet.ts.net:443": {
                    "Handlers": {
                        "/": { "Proxy": "http://127.0.0.1:3000" }
                    }
                }
            }
        });
        let inspection = inspect_tailscale_serve("my-host.tailnet.ts.net", &serve, 47820);
        assert!(inspection.matching_https_ports.is_empty());
        assert!(inspection.occupied_ports.contains(&443));
        assert!(inspection.other_target_https_ports.contains(&443));

        let ts_state = TailscaleServeState {
            dns_name: "my-host.tailnet.ts.net".to_owned(),
            inspection,
        };
        let (origins, cmd) = resolve_remote_access_origins_and_command(
            vec![
                "https://my-host.tailnet.ts.net".to_owned(),
                "https://custom.example.com".to_owned(),
            ],
            47820,
            Some(&ts_state),
        );
        // Self.DNSName 上で他アプリに転送中の :443 は DB 履歴からも除外され、外部独自 Origin のみ残る。
        assert_eq!(origins, vec!["https://custom.example.com".to_owned()]);
        assert_eq!(
            cmd,
            "tailscale serve --bg --https=8443 http://127.0.0.1:47820"
        );
    }

    #[test]
    fn recommended_port_falls_back_from_8443_to_10000_to_8444() {
        let serve_8443_busy = json!({
            "TCP": {
                "443": { "HTTPS": true },
                "8443": { "HTTPS": true }
            },
            "Web": {
                "my-host.tailnet.ts.net:443": {
                    "Handlers": { "/": { "Proxy": "http://127.0.0.1:3000" } }
                },
                "my-host.tailnet.ts.net:8443": {
                    "Handlers": { "/": { "Proxy": "http://127.0.0.1:3001" } }
                }
            }
        });
        let insp1 = inspect_tailscale_serve("my-host.tailnet.ts.net", &serve_8443_busy, 47820);
        assert_eq!(
            format_recommended_tailscale_command(47820, Some(&insp1)),
            "tailscale serve --bg --https=10000 http://127.0.0.1:47820"
        );

        let mut serve_10000_busy = serve_8443_busy;
        serve_10000_busy["TCP"]["10000"] = json!({ "HTTPS": true });
        let insp2 = inspect_tailscale_serve("my-host.tailnet.ts.net", &serve_10000_busy, 47820);
        assert_eq!(
            format_recommended_tailscale_command(47820, Some(&insp2)),
            "tailscale serve --bg --https=8444 http://127.0.0.1:47820"
        );
    }

    #[test]
    fn coexistence_443_other_app_and_8443_nexum_returns_only_8443() {
        let serve = json!({
            "TCP": {
                "443": { "HTTPS": true },
                "8443": { "HTTPS": true }
            },
            "Web": {
                "my-host.tailnet.ts.net:443": {
                    "Handlers": { "/": { "Proxy": "http://127.0.0.1:3000" } }
                },
                "my-host.tailnet.ts.net:8443": {
                    "Handlers": { "/": { "Proxy": "http://localhost:47820/" } }
                }
            }
        });
        let inspection = inspect_tailscale_serve("my-host.tailnet.ts.net.", &serve, 47820);
        assert_eq!(
            inspection
                .matching_https_ports
                .into_iter()
                .collect::<Vec<_>>(),
            vec![8443]
        );
        let ts_state = TailscaleServeState {
            dns_name: "my-host.tailnet.ts.net".to_owned(),
            inspection: inspect_tailscale_serve("my-host.tailnet.ts.net", &serve, 47820),
        };
        let (origins, cmd) = resolve_remote_access_origins_and_command(
            vec!["https://my-host.tailnet.ts.net".to_owned()],
            47820,
            Some(&ts_state),
        );
        assert_eq!(
            origins,
            vec!["https://my-host.tailnet.ts.net:8443".to_owned()]
        );
        assert_eq!(
            cmd,
            "tailscale serve --bg --https=8443 http://127.0.0.1:47820"
        );
    }

    #[test]
    fn foreground_serve_section_is_inspected_for_ipv6_loopback_and_conflicts() {
        let serve = json!({
            "Foreground": {
                "session-abc": {
                    "TCP": {
                        "443": { "HTTPS": true },
                        "10000": { "HTTPS": true }
                    },
                    "Web": {
                        "my-host.tailnet.ts.net:443": {
                            "Handlers": { "/": { "Proxy": "http://127.0.0.1:8080" } }
                        },
                        "my-host.tailnet.ts.net:10000": {
                            "Handlers": { "/": { "Proxy": "http://[::1]:47820" } }
                        }
                    }
                }
            }
        });
        let inspection = inspect_tailscale_serve("my-host.tailnet.ts.net", &serve, 47820);
        assert_eq!(
            inspection
                .matching_https_ports
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            vec![10000]
        );
        assert!(inspection.other_target_https_ports.contains(&443));
        assert!(!inspection.other_target_https_ports.contains(&10000));
    }

    #[test]
    fn pairing_start_rejects_443_routed_to_other_app_with_conflict_but_allows_8443_and_external() {
        let serve = json!({
            "TCP": {
                "443": { "HTTPS": true },
                "8443": { "HTTPS": true }
            },
            "Web": {
                "my-host.tailnet.ts.net:443": {
                    "Handlers": { "/": { "Proxy": "http://127.0.0.1:3000" } }
                },
                "my-host.tailnet.ts.net:8443": {
                    "Handlers": { "/": { "Proxy": "http://127.0.0.1:47820" } }
                }
            }
        });
        let ts_state = TailscaleServeState {
            dns_name: "my-host.tailnet.ts.net".to_owned(),
            inspection: inspect_tailscale_serve("my-host.tailnet.ts.net", &serve, 47820),
        };

        let conflict_origin =
            remote_auth::validate_rp_origin("https://my-host.tailnet.ts.net").expect("valid");
        let err = check_tailscale_pairing_conflict(&conflict_origin, Some(&ts_state))
            .expect_err("must reject 443 routed to other app");
        assert_eq!(err.code, ErrorCode::Conflict);

        let nexum_origin =
            remote_auth::validate_rp_origin("https://my-host.tailnet.ts.net:8443").expect("valid");
        assert!(check_tailscale_pairing_conflict(&nexum_origin, Some(&ts_state)).is_ok());

        let external_origin =
            remote_auth::validate_rp_origin("https://proxy.example.com").expect("valid");
        assert!(check_tailscale_pairing_conflict(&external_origin, Some(&ts_state)).is_ok());
    }
}
