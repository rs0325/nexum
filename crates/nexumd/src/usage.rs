//! `v1.5` 右ペイン向け使用量・コスト・残り利用枠サマリ (`usage.summary`)。

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nexum_contracts::{
    AuthLayer, BudgetGaugeItem, DriverDescriptor, HarnessConfig, ProviderAuthScheme,
    ProviderPresetDescriptor, ProviderQuotaNote, QuotaNoteKind, QuotaWindowMeasureKind,
    QuotaWindowSourceKind, SessionBudgetGauge, SessionUsageBreakdown, UsageDailyPoint,
    UsageDailyProviderCell, UsageMetricsBucket, UsageModelBreakdown, UsagePeriod,
    UsagePeriodSummary, UsageProviderBreakdown, UsageQuotaWindow, UsageSummaryParams,
    UsageSummaryResult, UsageWindowTotals,
};
use nexum_core::id::unix_time_ms;
use nexum_core::security::sanitize_plan_cli_env;
use nexum_drivers::runtime_override::apply_home_dir_env;
use nexum_drivers::{expand_tilde_path, find_executable};
use nexum_harness::config::HarnessRepository;
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_harness::llm::resolve_model_route;
use nexum_storage::{
    RollingDriverUsageRow, USAGE_MS_PER_DAY, USAGE_MS_PER_HOUR, UsageBucketGranularity,
    UsageWindowBucketRow, UsageWindowQueryResult, UsageWindowSessionRef, add_period_summary,
    aggregate_session_periods, clamp_tz_offset_minutes, lookup_model_pricing, split_model_override,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::AppState;
use crate::rpc::RpcError;

const TOP_SESSIONS_LIMIT: usize = 20;
const MS_PER_MINUTE_I64: i64 = 60_000;
const MS_PER_HOUR: u64 = USAGE_MS_PER_HOUR;
const MS_PER_DAY: u64 = USAGE_MS_PER_DAY;
const ROLLING_5H_MS: u64 = 5 * MS_PER_HOUR;
const ROLLING_7D_MS: u64 = 7 * MS_PER_DAY;
const MAX_ALL_TIME_SERIES_DAYS: i64 = 365;
const MAX_FILES_PER_PROVIDER: usize = 200;
const MAX_TAIL_BYTES_PER_FILE: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES_PER_PROVIDER: u64 = 64 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_EXTERNAL_SCAN_LOOKBACK_MS: u64 = 90 * MS_PER_DAY;
const EXTERNAL_SCAN_CACHE_TTL_MS: u64 = 30_000;
const EXTERNAL_SCAN_STALE_TTL_MS: u64 = 5 * 60_000;
const EXTERNAL_SCAN_CACHE_MAX_ENTRIES: usize = 32;
const AGY_QUOTA_CACHE_TTL_OK_MS: u64 = 60_000;
const AGY_QUOTA_CACHE_TTL_ERR_MS: u64 = 60_000;
const AGY_QUOTA_CACHE_MAX_ENTRIES: usize = 16;
const QUOTA_PROBE_STALE_TTL_MS: u64 = 15 * 60_000;
const COLD_USAGE_PROBE_WAIT_MS: u64 = 450;
const STARTUP_USAGE_WARMUP_DELAY: Duration = Duration::from_secs(2);
const AGY_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const AGY_PROBE_MIN_FALLBACK_BUDGET: Duration = Duration::from_millis(100);
const AGY_PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const AGY_MAX_OUTPUT_BYTES: usize = 64 * 1024;
const OAUTH_CREDENTIAL_MAX_BYTES: usize = 64 * 1024;
const OAUTH_RESPONSE_MAX_BYTES: usize = 64 * 1024;
const OAUTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const OAUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const OAUTH_QUOTA_CACHE_TTL_OK_MS: u64 = 120_000;
const OAUTH_QUOTA_CACHE_TTL_ERR_MS: u64 = 60_000;
const OAUTH_QUOTA_CACHE_TTL_429_DEFAULT_MS: u64 = 300_000;
const OAUTH_QUOTA_CACHE_429_MIN_SECS: u64 = 60;
const OAUTH_QUOTA_CACHE_429_MAX_SECS: u64 = 600;
const OAUTH_QUOTA_CACHE_MAX_ENTRIES: usize = 16;
const CLAUDE_OAUTH_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_WHAM_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
#[cfg(target_os = "macos")]
const MACOS_KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 100 万トークンあたりの API 参考単価（USD）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct ModelPricingRates {
    input_per_million_usd: f64,
    cache_read_per_million_usd: f64,
    cache_write_per_million_usd: f64,
    output_per_million_usd: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PeriodWindowSpec {
    period: UsagePeriod,
    granularity: UsageBucketGranularity,
    query_start_ms: u64,
    query_end_ms: u64,
    start_bucket_idx: i64,
    end_bucket_idx: i64,
    is_all_time: bool,
}

#[derive(Debug, Clone)]
struct ResolvedModelMeta {
    provider_id: String,
    provider_display_name: String,
    model_id: String,
    model_display_name: String,
    pricing: Option<ModelPricingRates>,
}

#[derive(Debug, Default)]
struct WindowAggregationOutput {
    window_totals: UsageWindowTotals,
    by_provider: Vec<UsageProviderBreakdown>,
    by_model: Vec<UsageModelBreakdown>,
    daily_series: Vec<UsageDailyPoint>,
}

/// `usage.summary` RPC を集計して返す。
pub(crate) async fn build_usage_summary(
    state: &Arc<AppState>,
    params: UsageSummaryParams,
) -> Result<UsageSummaryResult, RpcError> {
    let captured_at_ms = unix_time_ms();
    let tz_offset_minutes = clamp_tz_offset_minutes(params.tz_offset_minutes.unwrap_or(0));
    let today_start_ms = params
        .today_start_ms
        .unwrap_or_else(|| local_start_of_day_utc_ms(captured_at_ms, tz_offset_minutes));
    let month_start_ms = params
        .month_start_ms
        .unwrap_or_else(|| local_start_of_month_utc_ms(captured_at_ms, tz_offset_minutes));

    let rows = state
        .storage
        .collect_usage_data(today_start_ms, month_start_ms)
        .await?;

    let workspace_roots: HashMap<String, PathBuf> = state
        .storage
        .list_workspaces()
        .await?
        .into_iter()
        .map(|ws| (ws.workspace_id, PathBuf::from(ws.root_path)))
        .collect();

    let driver_descriptors = state.drivers.list_descriptors().await;
    let driver_auth_map: HashMap<String, AuthLayer> = driver_descriptors
        .iter()
        .map(|d| (d.driver_id.clone(), d.capabilities.auth_layer))
        .collect();
    let driver_display_map: HashMap<String, String> = driver_descriptors
        .iter()
        .map(|d| (d.driver_id.clone(), d.display_name.clone()))
        .collect();

    let mut harness_cache: HashMap<(Option<String>, String), Option<HarnessConfig>> =
        HashMap::new();

    let mut global = UsagePeriodSummary::default();
    let mut workspace_summary = params
        .workspace_id
        .as_ref()
        .map(|_| UsagePeriodSummary::default());
    let mut active_session: Option<SessionUsageBreakdown> = None;
    let mut candidate_sessions: Vec<SessionUsageBreakdown> = Vec::with_capacity(rows.len());
    let mut sessions_with_usage: HashSet<String> = HashSet::new();

    for row in rows {
        let auth_layer = driver_auth_map
            .get(&row.driver_id)
            .copied()
            .unwrap_or(AuthLayer::Mock);

        let (pricing, model_label, budget_policy) = if row.driver_id == BUILTIN_HARNESS_DRIVER_ID {
            let harness_name = row
                .harness_name
                .clone()
                .unwrap_or_else(|| "default".to_owned());
            let cache_key = (Some(row.workspace_id.clone()), harness_name.clone());
            let cfg_opt = harness_cache
                .entry(cache_key)
                .or_insert_with(|| {
                    let ws_root = workspace_roots.get(&row.workspace_id).cloned();
                    let repo = HarnessRepository::new(ws_root);
                    repo.get(&harness_name).ok().map(|loaded| loaded.config)
                })
                .clone();

            if let Some(cfg) = cfg_opt {
                let route = resolve_model_route(
                    &cfg.models,
                    row.harness_role.as_deref(),
                    row.model_override.as_deref(),
                );
                let pricing = lookup_model_pricing(
                    &state.providers,
                    Some(&route.provider_id),
                    &route.model_id,
                );
                let label = Some(format!("{}::{}", route.provider_id, route.model_id));
                (pricing, label, Some((cfg.name, cfg.policy.budget)))
            } else {
                let pricing = row.model_override.as_deref().and_then(|raw| {
                    let (pid, mid) = split_model_override(raw);
                    lookup_model_pricing(&state.providers, pid, mid)
                });
                (pricing, row.model_override.clone(), None)
            }
        } else {
            let pricing = row.model_override.as_deref().and_then(|raw| {
                let (pid, mid) = split_model_override(raw);
                lookup_model_pricing(&state.providers, pid, mid)
            });
            (pricing, row.model_override.clone(), None)
        };

        let periods = aggregate_session_periods(&row, today_start_ms, month_start_ms, pricing);
        if periods.all_time.input_tokens > 0
            || periods.all_time.output_tokens > 0
            || periods.all_time.cached_input_tokens > 0
            || periods.all_time.cache_creation_input_tokens > 0
            || periods.all_time.estimated_cost_usd > 0.0
        {
            sessions_with_usage.insert(row.session_id.clone());
        }
        add_period_summary(&mut global, &periods);
        if let (Some(target_ws), Some(ws_bucket)) =
            (params.workspace_id.as_deref(), workspace_summary.as_mut())
            && row.workspace_id == target_ws
        {
            add_period_summary(ws_bucket, &periods);
        }

        let budget_gauge = budget_policy.map(|(harness_name, budget)| {
            let turns = budget.max_turns.map(|limit| {
                build_budget_gauge_item(periods.all_time.turn_count as f64, f64::from(limit))
            });
            let input_tokens = budget.max_input_tokens.map(|limit| {
                build_budget_gauge_item(periods.all_time.input_tokens as f64, limit as f64)
            });
            let cost_usd = budget
                .max_cost_usd
                .map(|limit| build_budget_gauge_item(periods.all_time.estimated_cost_usd, limit));
            let limits_configured = turns.is_some() || input_tokens.is_some() || cost_usd.is_some();
            SessionBudgetGauge {
                harness_name,
                limits_configured,
                turns,
                input_tokens,
                cost_usd,
            }
        });

        let breakdown = SessionUsageBreakdown {
            session_id: row.session_id.clone(),
            workspace_id: row.workspace_id.clone(),
            title: row.title,
            driver_id: row.driver_id,
            auth_layer,
            model_label,
            metrics: periods.all_time,
            compaction_count: row.compaction_count,
            budget_gauge,
        };

        if params.session_id.as_deref() == Some(breakdown.session_id.as_str()) {
            active_session = Some(breakdown.clone());
        }

        let include_in_top = match params.workspace_id.as_deref() {
            Some(target_ws) => breakdown.workspace_id == target_ws,
            None => true,
        };
        if include_in_top {
            candidate_sessions.push(breakdown);
        }
    }

    candidate_sessions.sort_by(|a, b| {
        let tokens_a = a
            .metrics
            .input_tokens
            .saturating_add(a.metrics.output_tokens);
        let tokens_b = b
            .metrics
            .input_tokens
            .saturating_add(b.metrics.output_tokens);
        tokens_b
            .cmp(&tokens_a)
            .then_with(|| {
                b.metrics
                    .estimated_cost_usd
                    .total_cmp(&a.metrics.estimated_cost_usd)
            })
            .then_with(|| b.metrics.turn_count.cmp(&a.metrics.turn_count))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    candidate_sessions.truncate(TOP_SESSIONS_LIMIT);

    let quota_notes = build_provider_quota_notes(state, &driver_descriptors);

    let selected_period = params.period.unwrap_or_default();
    let window_spec = compute_period_window(
        selected_period,
        captured_at_ms,
        tz_offset_minutes,
        today_start_ms,
        month_start_ms,
    );

    let mut window_query = state
        .storage
        .query_usage_window_rows(
            window_spec.query_start_ms,
            window_spec.query_end_ms,
            tz_offset_minutes,
            window_spec.granularity,
        )
        .await?;

    let mut rolling_5h = state
        .storage
        .query_rolling_usage_by_driver(captured_at_ms.saturating_sub(ROLLING_5H_MS), captured_at_ms)
        .await?;
    let mut rolling_7d = state
        .storage
        .query_rolling_usage_by_driver(captured_at_ms.saturating_sub(ROLLING_7D_MS), captured_at_ms)
        .await?;

    // Nexum DB で既に UsageReported を記録済みの外部セッション UUID を抽出し、二重計上を防ぐ。
    let known_external_session_ids: HashSet<String> = state
        .storage
        .list_sessions(None)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|s| sessions_with_usage.contains(&s.session_id))
        .filter_map(|s| s.external_session_id)
        .filter(|id| !id.trim().is_empty())
        .collect();

    let scan_since_ms = compute_external_scan_since_ms(captured_at_ms, window_spec.query_start_ms);

    let claude_conn = state
        .storage
        .get_provider_connection("claude-cli")
        .await
        .ok()
        .flatten();
    let claude_usage_enabled = claude_conn.as_ref().is_none_or(|c| c.usage_access_enabled);
    let claude_home_override = claude_conn.and_then(|c| c.home_dir);

    let codex_conn = state
        .storage
        .get_provider_connection("acp:codex")
        .await
        .ok()
        .flatten();
    let codex_usage_enabled = codex_conn.as_ref().is_none_or(|c| c.usage_access_enabled);
    let codex_home_override = codex_conn.and_then(|c| c.home_dir);

    let agy_conn = state
        .storage
        .get_provider_connection("acp:agy")
        .await
        .ok()
        .flatten();
    let agy_enabled = agy_conn
        .as_ref()
        .is_none_or(|c| c.enabled && c.usage_access_enabled);
    let agy_binary_override = agy_conn.as_ref().and_then(|c| c.binary_path.clone());
    let agy_home_override = agy_conn.and_then(|c| c.home_dir);

    let force_refresh = params.force_refresh.unwrap_or(false);

    let claude_scan_fut = async {
        if !claude_usage_enabled {
            return Arc::new(Vec::new());
        }
        let dirs = resolve_claude_projects_dirs(claude_home_override.as_deref());
        scan_claude_local_usage_cached(dirs, scan_since_ms, captured_at_ms, force_refresh).await
    };

    let codex_scan_fut = async {
        if !codex_usage_enabled {
            return (Arc::new(Vec::new()), None);
        }
        let dirs = resolve_codex_sessions_dirs(codex_home_override.as_deref());
        scan_codex_local_usage_cached(dirs, scan_since_ms, captured_at_ms, force_refresh).await
    };

    let allow_remote_probe = state.allow_remote_usage_probe && remote_quota_probe_allowed();

    let agy_probe_fut = async {
        if !agy_enabled || !allow_remote_probe {
            return None;
        }
        probe_agy_quota_windows_cached(
            agy_binary_override.as_deref(),
            agy_home_override.as_deref(),
            captured_at_ms,
            force_refresh,
        )
        .await
    };

    let claude_quota_fut = async {
        if !claude_usage_enabled || !allow_remote_probe {
            return None;
        }
        fetch_claude_oauth_quota_cached(
            claude_home_override.as_deref(),
            captured_at_ms,
            force_refresh,
        )
        .await
    };

    let codex_quota_fut = async {
        if !codex_usage_enabled || !allow_remote_probe {
            return None;
        }
        fetch_codex_wham_quota_cached(
            codex_home_override.as_deref(),
            captured_at_ms,
            force_refresh,
        )
        .await
    };

    let (
        claude_raw_events,
        (codex_raw_events, codex_local_telemetry),
        agy_telemetry,
        claude_oauth_telemetry,
        codex_oauth_telemetry,
    ) = tokio::join!(
        claude_scan_fut,
        codex_scan_fut,
        agy_probe_fut,
        claude_quota_fut,
        codex_quota_fut
    );

    let codex_telemetry = merge_plan_quota_telemetry(codex_oauth_telemetry, codex_local_telemetry);

    let external_events: Vec<&ExternalUsageEvent> = claude_raw_events
        .iter()
        .chain(codex_raw_events.iter())
        .filter(|ev| !known_external_session_ids.contains(&ev.session_id))
        .collect();

    merge_external_events_into_rolling(
        &mut rolling_5h,
        &external_events,
        captured_at_ms.saturating_sub(ROLLING_5H_MS),
        captured_at_ms,
    );
    merge_external_events_into_rolling(
        &mut rolling_7d,
        &external_events,
        captured_at_ms.saturating_sub(ROLLING_7D_MS),
        captured_at_ms,
    );

    if !external_events.is_empty() {
        merge_external_events_into_global(
            &mut global,
            &external_events,
            today_start_ms,
            month_start_ms,
            &state.providers,
        );
        merge_external_events_into_window_query(
            &mut window_query,
            &external_events,
            window_spec,
            tz_offset_minutes,
        );
    }

    let aggregation = aggregate_window_metrics(
        &window_query,
        window_spec,
        tz_offset_minutes,
        |workspace_id, driver_id, model_override, harness_name, harness_role| {
            resolve_row_model_meta(
                workspace_id,
                driver_id,
                model_override,
                harness_name,
                harness_role,
                &state.providers,
                &driver_display_map,
                &workspace_roots,
                &mut harness_cache,
            )
        },
    );

    let quota_windows = build_quota_windows(
        captured_at_ms,
        active_session.as_ref(),
        &driver_descriptors,
        &driver_display_map,
        &rolling_5h,
        &rolling_7d,
        claude_oauth_telemetry.as_ref(),
        codex_telemetry.as_ref(),
        agy_telemetry.as_deref(),
    );

    let cache_savings_microdollars = aggregation.window_totals.cache_savings_microdollars;

    Ok(UsageSummaryResult {
        captured_at_ms,
        global,
        workspace: workspace_summary,
        active_session,
        top_sessions: candidate_sessions,
        quota_notes,
        selected_period,
        window_totals: aggregation.window_totals,
        cache_savings_microdollars,
        by_provider: aggregation.by_provider,
        by_model: aggregation.by_model,
        daily_series: aggregation.daily_series,
        quota_windows,
    })
}

fn build_budget_gauge_item(used: f64, limit: f64) -> BudgetGaugeItem {
    let safe_used = if used.is_finite() && used >= 0.0 {
        used
    } else {
        0.0
    };
    let safe_limit = if limit.is_finite() && limit > 0.0 {
        limit
    } else {
        0.0
    };
    let remaining = (safe_limit - safe_used).max(0.0);
    let ratio = if safe_limit > 0.0 {
        let raw_ratio = safe_used / safe_limit;
        if raw_ratio.is_finite() {
            raw_ratio
        } else {
            0.0
        }
    } else {
        0.0
    };
    BudgetGaugeItem {
        used: safe_used,
        limit: safe_limit,
        remaining,
        ratio,
    }
}

fn build_provider_quota_notes(
    state: &Arc<AppState>,
    drivers: &[nexum_contracts::DriverDescriptor],
) -> Vec<ProviderQuotaNote> {
    let mut notes = Vec::new();

    for driver in drivers {
        if driver.capabilities.auth_layer == AuthLayer::Mock {
            continue;
        }
        let (pricing_available, quota_note_kind) = if driver.driver_id == BUILTIN_HARNESS_DRIVER_ID
        {
            (true, QuotaNoteKind::HarnessBudgeted)
        } else {
            (false, QuotaNoteKind::PlanCliManaged)
        };
        notes.push(ProviderQuotaNote {
            driver_or_provider_id: driver.driver_id.clone(),
            display_name: driver.display_name.clone(),
            auth_layer: driver.capabilities.auth_layer,
            configured: driver.availability.available,
            pricing_available,
            quota_note_kind,
        });
    }

    for provider in &state.providers {
        let configured = match provider.auth_scheme {
            ProviderAuthScheme::NoneLocalOnly => true,
            ProviderAuthScheme::KeyringApiKey | ProviderAuthScheme::CloudIam => state
                .secret_store
                .get_provider_key(&provider.provider_id)
                .ok()
                .flatten()
                .is_some(),
        };
        let pricing_available = provider.models.iter().any(|m| {
            m.input_cost_per_million_usd.is_some() && m.output_cost_per_million_usd.is_some()
        });
        let quota_note_kind = match provider.auth_scheme {
            ProviderAuthScheme::NoneLocalOnly => QuotaNoteKind::LocalFree,
            ProviderAuthScheme::KeyringApiKey | ProviderAuthScheme::CloudIam => {
                QuotaNoteKind::ApiPayAsYouGo
            }
        };
        notes.push(ProviderQuotaNote {
            driver_or_provider_id: provider.provider_id.clone(),
            display_name: provider.display_name.clone(),
            auth_layer: AuthLayer::ApiKeyOrIam,
            configured,
            pricing_available,
            quota_note_kind,
        });
    }

    notes
}

fn local_start_of_day_utc_ms(now_ms: u64, tz_offset_minutes: i32) -> u64 {
    let local_day_idx =
        utc_to_local_bucket_index(now_ms, tz_offset_minutes, UsageBucketGranularity::Daily);
    local_bucket_start_utc_ms(
        local_day_idx,
        tz_offset_minutes,
        UsageBucketGranularity::Daily,
    )
}

fn local_start_of_month_utc_ms(now_ms: u64, tz_offset_minutes: i32) -> u64 {
    let local_day_idx =
        utc_to_local_bucket_index(now_ms, tz_offset_minutes, UsageBucketGranularity::Daily);
    let (year, month, _day) = civil_from_days(local_day_idx);
    let first_of_month_days = days_from_civil(year, month, 1);
    local_bucket_start_utc_ms(
        first_of_month_days,
        tz_offset_minutes,
        UsageBucketGranularity::Daily,
    )
}

/// Howard Hinnant のアルゴリズムで Unix エポック日数から `(year, month, day)` を計算する。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn tz_offset_ms(tz_offset_minutes: i32) -> i64 {
    i64::from(clamp_tz_offset_minutes(tz_offset_minutes)).saturating_mul(MS_PER_MINUTE_I64)
}

fn utc_to_local_bucket_index(
    utc_ms: u64,
    tz_offset_minutes: i32,
    granularity: UsageBucketGranularity,
) -> i64 {
    let offset_ms = tz_offset_ms(tz_offset_minutes);
    let utc_i64 = i64::try_from(utc_ms).unwrap_or(i64::MAX);
    let local_ms = utc_i64.saturating_sub(offset_ms);
    let bucket_size = granularity.bucket_size_ms() as i64;
    local_ms.div_euclid(bucket_size)
}

fn local_bucket_start_utc_ms(
    bucket_index: i64,
    tz_offset_minutes: i32,
    granularity: UsageBucketGranularity,
) -> u64 {
    let offset_ms = tz_offset_ms(tz_offset_minutes);
    let bucket_size = granularity.bucket_size_ms() as i64;
    let start_i64 = bucket_index
        .saturating_mul(bucket_size)
        .saturating_add(offset_ms);
    u64::try_from(start_i64).unwrap_or(0)
}

fn format_bucket_date_key(bucket_index: i64, granularity: UsageBucketGranularity) -> String {
    match granularity {
        UsageBucketGranularity::Hourly => {
            let hour = bucket_index.rem_euclid(24);
            format!("{hour:02}:00")
        }
        UsageBucketGranularity::Daily => {
            let (year, month, day) = civil_from_days(bucket_index);
            format!("{year:04}-{month:02}-{day:02}")
        }
    }
}

fn compute_period_window(
    period: UsagePeriod,
    captured_at_ms: u64,
    tz_offset_minutes: i32,
    today_start_ms: u64,
    month_start_ms: u64,
) -> PeriodWindowSpec {
    match period {
        UsagePeriod::Last24h => {
            let granularity = UsageBucketGranularity::Hourly;
            let end_bucket_idx =
                utc_to_local_bucket_index(captured_at_ms, tz_offset_minutes, granularity);
            let start_bucket_idx = end_bucket_idx.saturating_sub(23);
            let query_start_ms =
                local_bucket_start_utc_ms(start_bucket_idx, tz_offset_minutes, granularity);
            PeriodWindowSpec {
                period,
                granularity,
                query_start_ms,
                query_end_ms: captured_at_ms,
                start_bucket_idx,
                end_bucket_idx,
                is_all_time: false,
            }
        }
        UsagePeriod::Last7d | UsagePeriod::Last30d | UsagePeriod::Last90d => {
            let days: i64 = match period {
                UsagePeriod::Last7d => 7,
                UsagePeriod::Last30d => 30,
                UsagePeriod::Last90d => 90,
                _ => 30,
            };
            let granularity = UsageBucketGranularity::Daily;
            let end_bucket_idx =
                utc_to_local_bucket_index(captured_at_ms, tz_offset_minutes, granularity);
            let start_bucket_idx = end_bucket_idx.saturating_sub(days - 1);
            let query_start_ms =
                local_bucket_start_utc_ms(start_bucket_idx, tz_offset_minutes, granularity);
            PeriodWindowSpec {
                period,
                granularity,
                query_start_ms,
                query_end_ms: captured_at_ms,
                start_bucket_idx,
                end_bucket_idx,
                is_all_time: false,
            }
        }
        UsagePeriod::Today => {
            let granularity = UsageBucketGranularity::Hourly;
            let end_bucket_idx =
                utc_to_local_bucket_index(captured_at_ms, tz_offset_minutes, granularity);
            let raw_start_idx =
                utc_to_local_bucket_index(today_start_ms, tz_offset_minutes, granularity);
            let start_bucket_idx = raw_start_idx
                .max(end_bucket_idx.saturating_sub(23))
                .min(end_bucket_idx);
            let min_bucket_start_ms =
                local_bucket_start_utc_ms(start_bucket_idx, tz_offset_minutes, granularity);
            let query_start_ms = today_start_ms.max(min_bucket_start_ms).min(captured_at_ms);
            PeriodWindowSpec {
                period,
                granularity,
                query_start_ms,
                query_end_ms: captured_at_ms,
                start_bucket_idx,
                end_bucket_idx,
                is_all_time: false,
            }
        }
        UsagePeriod::ThisMonth => {
            let granularity = UsageBucketGranularity::Daily;
            let end_bucket_idx =
                utc_to_local_bucket_index(captured_at_ms, tz_offset_minutes, granularity);
            let raw_start_idx =
                utc_to_local_bucket_index(month_start_ms, tz_offset_minutes, granularity);
            let start_bucket_idx = raw_start_idx
                .max(end_bucket_idx.saturating_sub(31))
                .min(end_bucket_idx);
            let min_bucket_start_ms =
                local_bucket_start_utc_ms(start_bucket_idx, tz_offset_minutes, granularity);
            let query_start_ms = month_start_ms.max(min_bucket_start_ms).min(captured_at_ms);
            PeriodWindowSpec {
                period,
                granularity,
                query_start_ms,
                query_end_ms: captured_at_ms,
                start_bucket_idx,
                end_bucket_idx,
                is_all_time: false,
            }
        }
        UsagePeriod::AllTime => {
            let granularity = UsageBucketGranularity::Daily;
            let end_bucket_idx =
                utc_to_local_bucket_index(captured_at_ms, tz_offset_minutes, granularity);
            let start_bucket_idx = end_bucket_idx.saturating_sub(29);
            PeriodWindowSpec {
                period,
                granularity,
                query_start_ms: 0,
                query_end_ms: captured_at_ms,
                start_bucket_idx,
                end_bucket_idx,
                is_all_time: true,
            }
        }
    }
}

/// ドライバー ID / モデル ID が Anthropic・Claude 系（`input_tokens` が非キャッシュ分のみを
/// 排他報告する仕様）かどうかを判定する。
fn is_exclusive_cache_input(driver_id: &str, model_id: Option<&str>) -> bool {
    let driver = driver_id.trim().to_ascii_lowercase();
    if driver.contains("claude") || driver.contains("anthropic") {
        return true;
    }
    if let Some(model) = model_id {
        let model_lower = model.trim().to_ascii_lowercase();
        if model_lower.contains("claude") || model_lower.contains("anthropic") {
            return true;
        }
    }
    false
}

fn compute_uncached_input_tokens(
    input_tokens: u64,
    cached_input_tokens: u64,
    exclusive_cache_input: bool,
) -> u64 {
    if exclusive_cache_input {
        // Anthropic / Claude 系では `input_tokens` 自体が非キャッシュ入力トークンを表す。
        input_tokens
    } else {
        // OpenAI / Codex / Gemini 等では `input_tokens` に `cached_input_tokens` が含まれる。
        input_tokens.saturating_sub(cached_input_tokens)
    }
}

fn compute_processed_tokens(
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_input_tokens: u64,
    output_tokens: u64,
    exclusive_cache_input: bool,
) -> (u64, u64) {
    let uncached =
        compute_uncached_input_tokens(input_tokens, cached_input_tokens, exclusive_cache_input);
    let processed = cached_input_tokens
        .saturating_add(uncached)
        .saturating_add(cache_creation_input_tokens)
        .saturating_add(output_tokens);
    (uncached, processed)
}

fn tokens_rate_to_microdollars(tokens: u64, rate_per_million_usd: f64) -> u64 {
    if tokens == 0 || !rate_per_million_usd.is_finite() || rate_per_million_usd <= 0.0 {
        return 0;
    }
    let val = (tokens as f64) * rate_per_million_usd;
    if !val.is_finite() || val <= 0.0 {
        0
    } else if val >= (u64::MAX as f64) {
        u64::MAX
    } else {
        val.round() as u64
    }
}

fn safe_share_ratio(part: u64, total: u64) -> f64 {
    if total == 0 || part == 0 {
        return 0.0;
    }
    let ratio = (part as f64) / (total as f64);
    if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn normalize_model_key(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let without_provider = trimmed
        .rsplit_once("::")
        .map(|(_, m)| m)
        .unwrap_or(trimmed.as_str());
    let without_slash = without_provider
        .rsplit_once('/')
        .map(|(_, m)| m)
        .unwrap_or(without_provider);
    let without_bedrock_prefix = without_slash
        .strip_prefix("anthropic.")
        .or_else(|| without_slash.strip_prefix("openai."))
        .or_else(|| without_slash.strip_prefix("google."))
        .unwrap_or(without_slash);
    let without_version_tag = without_bedrock_prefix
        .split_once(':')
        .map(|(m, _)| m)
        .unwrap_or(without_bedrock_prefix);
    without_version_tag.trim().to_owned()
}

/// 主要モデル（Claude 4.x / GPT-5.x / GPT-4.1 / o3 / o4-mini / Gemini 2.5 等）の
/// API 参考単価テーブル（100 万トークンあたり USD）。
fn lookup_builtin_api_pricing(model_id: &str) -> Option<ModelPricingRates> {
    let key = normalize_model_key(model_id);
    if key.is_empty() || key == "unknown" || key == "default" {
        return None;
    }

    // Claude 系（Anthropic: キャッシュ読取 0.1x / キャッシュ書込 1.25x）
    if key.contains("claude") {
        if key.contains("opus-4-5")
            || key.contains("opus-4.5")
            || key.contains("opus-4-6")
            || key.contains("opus-4.6")
        {
            return Some(ModelPricingRates {
                input_per_million_usd: 5.0,
                cache_read_per_million_usd: 0.5,
                cache_write_per_million_usd: 6.25,
                output_per_million_usd: 25.0,
            });
        }
        if key.contains("opus-4") || key.contains("4-opus") {
            return Some(ModelPricingRates {
                input_per_million_usd: 15.0,
                cache_read_per_million_usd: 1.5,
                cache_write_per_million_usd: 18.75,
                output_per_million_usd: 75.0,
            });
        }
        if key.contains("sonnet-4")
            || key.contains("4-sonnet")
            || key.contains("3-7-sonnet")
            || key.contains("3.7-sonnet")
            || key.contains("3-5-sonnet")
            || key.contains("3.5-sonnet")
        {
            return Some(ModelPricingRates {
                input_per_million_usd: 3.0,
                cache_read_per_million_usd: 0.3,
                cache_write_per_million_usd: 3.75,
                output_per_million_usd: 15.0,
            });
        }
        if key.contains("haiku-4")
            || key.contains("4-haiku")
            || key.contains("3-5-haiku")
            || key.contains("3.5-haiku")
        {
            return Some(ModelPricingRates {
                input_per_million_usd: 0.8,
                cache_read_per_million_usd: 0.08,
                cache_write_per_million_usd: 1.0,
                output_per_million_usd: 4.0,
            });
        }
    }

    // OpenAI GPT-5.x / GPT-4.1 / GPT-4o / o3 / o4-mini
    if key.starts_with("gpt-5") {
        if key.contains("nano") {
            return Some(ModelPricingRates {
                input_per_million_usd: 0.05,
                cache_read_per_million_usd: 0.005,
                cache_write_per_million_usd: 0.05,
                output_per_million_usd: 0.4,
            });
        }
        if key.contains("mini") {
            return Some(ModelPricingRates {
                input_per_million_usd: 0.25,
                cache_read_per_million_usd: 0.025,
                cache_write_per_million_usd: 0.25,
                output_per_million_usd: 2.0,
            });
        }
        if key.contains("pro") {
            return Some(ModelPricingRates {
                input_per_million_usd: 15.0,
                cache_read_per_million_usd: 1.5,
                cache_write_per_million_usd: 15.0,
                output_per_million_usd: 120.0,
            });
        }
        return Some(ModelPricingRates {
            input_per_million_usd: 1.25,
            cache_read_per_million_usd: 0.125,
            cache_write_per_million_usd: 1.25,
            output_per_million_usd: 10.0,
        });
    }
    if key.starts_with("gpt-4.1") {
        if key.contains("nano") {
            return Some(ModelPricingRates {
                input_per_million_usd: 0.1,
                cache_read_per_million_usd: 0.025,
                cache_write_per_million_usd: 0.1,
                output_per_million_usd: 0.4,
            });
        }
        if key.contains("mini") {
            return Some(ModelPricingRates {
                input_per_million_usd: 0.4,
                cache_read_per_million_usd: 0.1,
                cache_write_per_million_usd: 0.4,
                output_per_million_usd: 1.6,
            });
        }
        return Some(ModelPricingRates {
            input_per_million_usd: 2.0,
            cache_read_per_million_usd: 0.5,
            cache_write_per_million_usd: 2.0,
            output_per_million_usd: 8.0,
        });
    }
    if key.starts_with("gpt-4o") {
        if key.contains("mini") {
            return Some(ModelPricingRates {
                input_per_million_usd: 0.15,
                cache_read_per_million_usd: 0.075,
                cache_write_per_million_usd: 0.15,
                output_per_million_usd: 0.6,
            });
        }
        return Some(ModelPricingRates {
            input_per_million_usd: 2.5,
            cache_read_per_million_usd: 1.25,
            cache_write_per_million_usd: 2.5,
            output_per_million_usd: 10.0,
        });
    }
    if key == "o3" || key.starts_with("o3-") {
        if key.contains("mini") {
            return Some(ModelPricingRates {
                input_per_million_usd: 1.1,
                cache_read_per_million_usd: 0.55,
                cache_write_per_million_usd: 1.1,
                output_per_million_usd: 4.4,
            });
        }
        if key.contains("pro") {
            return Some(ModelPricingRates {
                input_per_million_usd: 20.0,
                cache_read_per_million_usd: 5.0,
                cache_write_per_million_usd: 20.0,
                output_per_million_usd: 80.0,
            });
        }
        return Some(ModelPricingRates {
            input_per_million_usd: 2.0,
            cache_read_per_million_usd: 0.5,
            cache_write_per_million_usd: 2.0,
            output_per_million_usd: 8.0,
        });
    }
    if key == "o4-mini" || key.starts_with("o4-mini-") {
        return Some(ModelPricingRates {
            input_per_million_usd: 1.1,
            cache_read_per_million_usd: 0.275,
            cache_write_per_million_usd: 1.1,
            output_per_million_usd: 4.4,
        });
    }

    // Google Gemini 2.5 / 3.x
    if key.starts_with("gemini-") {
        if key.contains("2.5-flash-lite") {
            return Some(ModelPricingRates {
                input_per_million_usd: 0.1,
                cache_read_per_million_usd: 0.025,
                cache_write_per_million_usd: 0.1,
                output_per_million_usd: 0.4,
            });
        }
        if key.contains("2.5-flash") || key.contains("2.0-flash") {
            return Some(ModelPricingRates {
                input_per_million_usd: 0.15,
                cache_read_per_million_usd: 0.0375,
                cache_write_per_million_usd: 0.15,
                output_per_million_usd: 0.6,
            });
        }
        if key.contains("2.5-pro") {
            return Some(ModelPricingRates {
                input_per_million_usd: 1.25,
                cache_read_per_million_usd: 0.3125,
                cache_write_per_million_usd: 1.25,
                output_per_million_usd: 10.0,
            });
        }
        if key.contains("3.1-pro") || key.contains("3-pro") {
            return Some(ModelPricingRates {
                input_per_million_usd: 2.0,
                cache_read_per_million_usd: 0.5,
                cache_write_per_million_usd: 2.0,
                output_per_million_usd: 12.0,
            });
        }
        if key.contains("3.1-flash") || key.contains("3-flash") {
            return Some(ModelPricingRates {
                input_per_million_usd: 0.3,
                cache_read_per_million_usd: 0.075,
                cache_write_per_million_usd: 0.3,
                output_per_million_usd: 2.5,
            });
        }
    }

    None
}

fn derive_cache_rates(
    model_id: &str,
    input_per_million_usd: f64,
    output_per_million_usd: f64,
) -> ModelPricingRates {
    if input_per_million_usd <= 0.0 && output_per_million_usd <= 0.0 {
        return ModelPricingRates {
            input_per_million_usd: 0.0,
            cache_read_per_million_usd: 0.0,
            cache_write_per_million_usd: 0.0,
            output_per_million_usd: 0.0,
        };
    }
    let key = normalize_model_key(model_id);
    if key.contains("claude") {
        ModelPricingRates {
            input_per_million_usd,
            cache_read_per_million_usd: input_per_million_usd * 0.1,
            cache_write_per_million_usd: input_per_million_usd * 1.25,
            output_per_million_usd,
        }
    } else if key.starts_with("gpt-5") {
        ModelPricingRates {
            input_per_million_usd,
            cache_read_per_million_usd: input_per_million_usd * 0.1,
            cache_write_per_million_usd: input_per_million_usd,
            output_per_million_usd,
        }
    } else {
        ModelPricingRates {
            input_per_million_usd,
            cache_read_per_million_usd: input_per_million_usd * 0.25,
            cache_write_per_million_usd: input_per_million_usd,
            output_per_million_usd,
        }
    }
}

fn resolve_model_pricing(
    providers: &[ProviderPresetDescriptor],
    provider_hint: Option<&str>,
    model_id: &str,
) -> Option<ModelPricingRates> {
    if let Some((input, output)) = lookup_model_pricing(providers, provider_hint, model_id) {
        return Some(derive_cache_rates(model_id, input, output));
    }
    lookup_builtin_api_pricing(model_id)
}

fn format_provider_display_name(
    driver_id: &str,
    driver_display_map: &HashMap<String, String>,
) -> String {
    if let Some(name) = driver_display_map.get(driver_id)
        && !name.trim().is_empty()
    {
        return name.clone();
    }
    match driver_id {
        BUILTIN_HARNESS_DRIVER_ID => "Nexum Harness".to_owned(),
        "codex" | "acp:codex" => "Codex".to_owned(),
        "claude" | "claude-cli" | "acp:claude" => "Claude".to_owned(),
        "antigravity" | "acp:agy" => "Antigravity".to_owned(),
        "gemini" | "acp:gemini" => "Gemini".to_owned(),
        "opencode" | "acp:opencode" => "OpenCode".to_owned(),
        other => other.to_owned(),
    }
}

fn format_model_display_name(
    providers: &[ProviderPresetDescriptor],
    provider_hint: Option<&str>,
    model_id: &str,
) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() || trimmed == "unknown" {
        return "Unknown".to_owned();
    }
    if let Some(pid) = provider_hint
        && let Some(p) = providers.iter().find(|p| p.provider_id == pid)
        && let Some(m) = p.models.iter().find(|m| m.model_id == trimmed)
    {
        return m.display_name.clone();
    }
    if let Some(m) = providers
        .iter()
        .flat_map(|p| p.models.iter())
        .find(|m| m.model_id == trimmed)
    {
        return m.display_name.clone();
    }
    trimmed.to_owned()
}

#[allow(clippy::too_many_arguments)]
fn resolve_row_model_meta(
    workspace_id: &str,
    driver_id: &str,
    model_override: Option<&str>,
    harness_name: Option<&str>,
    harness_role: Option<&str>,
    providers: &[ProviderPresetDescriptor],
    driver_display_map: &HashMap<String, String>,
    workspace_roots: &HashMap<String, PathBuf>,
    harness_cache: &mut HashMap<(Option<String>, String), Option<HarnessConfig>>,
) -> ResolvedModelMeta {
    let provider_id = driver_id.to_owned();
    let provider_display_name = format_provider_display_name(driver_id, driver_display_map);

    if driver_id == BUILTIN_HARNESS_DRIVER_ID {
        let h_name = harness_name.unwrap_or("default").to_owned();
        let cache_key = (Some(workspace_id.to_owned()), h_name.clone());
        let cfg_opt = harness_cache
            .entry(cache_key)
            .or_insert_with(|| {
                let ws_root = workspace_roots.get(workspace_id).cloned();
                let repo = HarnessRepository::new(ws_root);
                repo.get(&h_name).ok().map(|loaded| loaded.config)
            })
            .clone();

        if let Some(cfg) = cfg_opt {
            let route = resolve_model_route(&cfg.models, harness_role, model_override);
            let pricing =
                resolve_model_pricing(providers, Some(&route.provider_id), &route.model_id);
            let model_display_name =
                format_model_display_name(providers, Some(&route.provider_id), &route.model_id);
            return ResolvedModelMeta {
                provider_id,
                provider_display_name,
                model_id: route.model_id,
                model_display_name,
                pricing,
            };
        }
    }

    let (provider_hint, model_id_raw) = model_override
        .map(split_model_override)
        .unwrap_or((None, "unknown"));
    let model_id = if model_id_raw.is_empty() {
        "unknown".to_owned()
    } else {
        model_id_raw.to_owned()
    };
    let pricing = resolve_model_pricing(providers, provider_hint, &model_id);
    let model_display_name = format_model_display_name(providers, provider_hint, &model_id);

    ResolvedModelMeta {
        provider_id,
        provider_display_name,
        model_id,
        model_display_name,
        pricing,
    }
}

/// 報告済みコストを 4 種別（入力 / キャッシュ読取 / キャッシュ書込 / 出力）の重みに応じて
/// 合計一致（誤差ゼロ）で配分する。
fn distribute_reported_cost(total_micro: u64, weights: [f64; 4]) -> [u64; 4] {
    if total_micro == 0 {
        return [0; 4];
    }
    let clean_weights: [f64; 4] = weights.map(|w| if w.is_finite() && w > 0.0 { w } else { 0.0 });
    let sum: f64 = clean_weights.iter().sum();
    if sum <= 0.0 {
        return [total_micro, 0, 0, 0];
    }

    let mut parts = [0u64; 4];
    let mut assigned = 0u64;
    let mut max_idx = 0usize;
    let mut max_weight = -1.0f64;

    for (idx, &w) in clean_weights.iter().enumerate() {
        if w > max_weight {
            max_weight = w;
            max_idx = idx;
        }
        let share = ((total_micro as f64) * (w / sum)).floor() as u64;
        parts[idx] = share;
        assigned = assigned.saturating_add(share);
    }

    let remainder = total_micro.saturating_sub(assigned);
    parts[max_idx] = parts[max_idx].saturating_add(remainder);
    parts
}

#[derive(Default)]
struct ProviderAcc {
    display_name: String,
    sessions: HashSet<String>,
    processed_tokens: u64,
    cost_microdollars: u64,
    has_priced: bool,
    has_unpriced: bool,
}

#[derive(Default)]
struct ModelAcc {
    provider_display_name: String,
    model_display_name: String,
    sessions: HashSet<String>,
    processed_tokens: u64,
    cost_microdollars: u64,
    has_priced: bool,
    has_unpriced: bool,
}

#[derive(Default)]
struct DailyCellAcc {
    cost_microdollars: u64,
    processed_tokens: u64,
}

fn aggregate_window_metrics<F>(
    query: &UsageWindowQueryResult,
    spec: PeriodWindowSpec,
    tz_offset_minutes: i32,
    mut resolve_meta: F,
) -> WindowAggregationOutput
where
    F: FnMut(&str, &str, Option<&str>, Option<&str>, Option<&str>) -> ResolvedModelMeta,
{
    let mut totals = UsageWindowTotals::default();
    let mut provider_map: HashMap<String, ProviderAcc> = HashMap::new();
    let mut model_map: HashMap<(String, String), ModelAcc> = HashMap::new();
    let mut bucket_cells: HashMap<i64, BTreeMap<String, DailyCellAcc>> = HashMap::new();
    let mut all_sessions: HashSet<String> = HashSet::new();
    let mut total_usage_events: u64 = 0;

    for s in &query.sessions {
        let meta = resolve_meta(
            &s.workspace_id,
            &s.driver_id,
            s.model_override.as_deref(),
            s.harness_name.as_deref(),
            s.harness_role.as_deref(),
        );
        all_sessions.insert(s.session_id.clone());

        let p_acc = provider_map
            .entry(meta.provider_id.clone())
            .or_insert_with(|| ProviderAcc {
                display_name: meta.provider_display_name.clone(),
                ..ProviderAcc::default()
            });
        p_acc.sessions.insert(s.session_id.clone());

        let m_acc = model_map
            .entry((meta.provider_id, meta.model_id))
            .or_insert_with(|| ModelAcc {
                provider_display_name: meta.provider_display_name,
                model_display_name: meta.model_display_name,
                ..ModelAcc::default()
            });
        m_acc.sessions.insert(s.session_id.clone());
    }

    let mut min_observed_bucket: Option<i64> = None;

    for row in &query.rows {
        total_usage_events = total_usage_events.saturating_add(row.event_count);
        min_observed_bucket = Some(
            min_observed_bucket
                .map(|cur| cur.min(row.bucket_index))
                .unwrap_or(row.bucket_index),
        );

        let meta = resolve_meta(
            &row.workspace_id,
            &row.driver_id,
            row.model_override.as_deref(),
            row.harness_name.as_deref(),
            row.harness_role.as_deref(),
        );

        let exclusive_cache = is_exclusive_cache_input(&row.driver_id, Some(&meta.model_id));

        let (uncached_input, processed_tokens) = compute_processed_tokens(
            row.input_tokens,
            row.cached_input_tokens,
            row.cache_creation_input_tokens,
            row.output_tokens,
            exclusive_cache,
        );

        let (unrep_uncached, unrep_processed) = compute_processed_tokens(
            row.unreported_input_tokens,
            row.unreported_cached_input_tokens,
            row.unreported_cache_creation_input_tokens,
            row.unreported_output_tokens,
            exclusive_cache,
        );

        let (est_in, est_cr, est_cw, est_out, unpriced_tokens, row_has_priced, row_has_unpriced) =
            if let Some(rates) = meta.pricing {
                let c_in = tokens_rate_to_microdollars(unrep_uncached, rates.input_per_million_usd);
                let c_cr = tokens_rate_to_microdollars(
                    row.unreported_cached_input_tokens,
                    rates.cache_read_per_million_usd,
                );
                let c_cw = tokens_rate_to_microdollars(
                    row.unreported_cache_creation_input_tokens,
                    rates.cache_write_per_million_usd,
                );
                let c_out = tokens_rate_to_microdollars(
                    row.unreported_output_tokens,
                    rates.output_per_million_usd,
                );
                (c_in, c_cr, c_cw, c_out, 0, true, false)
            } else {
                let has_rep = row.reported_cost_event_count > 0;
                let has_unrep = unrep_processed > 0;
                (0, 0, 0, 0, unrep_processed, has_rep, has_unrep)
            };

        let [rep_in, rep_cr, rep_cw, rep_out] = if row.reported_cost_microdollars > 0 {
            let rep_input_raw = row.input_tokens.saturating_sub(row.unreported_input_tokens);
            let rep_cached_raw = row
                .cached_input_tokens
                .saturating_sub(row.unreported_cached_input_tokens);
            let rep_cw_raw = row
                .cache_creation_input_tokens
                .saturating_sub(row.unreported_cache_creation_input_tokens);
            let rep_out_raw = row
                .output_tokens
                .saturating_sub(row.unreported_output_tokens);
            let rep_uncached_raw =
                compute_uncached_input_tokens(rep_input_raw, rep_cached_raw, exclusive_cache);
            let weights = if let Some(rates) = meta.pricing {
                [
                    (rep_uncached_raw as f64) * rates.input_per_million_usd,
                    (rep_cached_raw as f64) * rates.cache_read_per_million_usd,
                    (rep_cw_raw as f64) * rates.cache_write_per_million_usd,
                    (rep_out_raw as f64) * rates.output_per_million_usd,
                ]
            } else {
                [
                    rep_uncached_raw as f64,
                    rep_cached_raw as f64,
                    rep_cw_raw as f64,
                    rep_out_raw as f64,
                ]
            };
            distribute_reported_cost(row.reported_cost_microdollars, weights)
        } else {
            [0; 4]
        };

        let row_input_cost = est_in.saturating_add(rep_in);
        let row_cache_read_cost = est_cr.saturating_add(rep_cr);
        let row_cache_write_cost = est_cw.saturating_add(rep_cw);
        let row_output_cost = est_out.saturating_add(rep_out);
        let row_total_cost = row_input_cost
            .saturating_add(row_cache_read_cost)
            .saturating_add(row_cache_write_cost)
            .saturating_add(row_output_cost);

        let row_cache_savings = meta
            .pricing
            .map(|rates| {
                let savings_rate =
                    (rates.input_per_million_usd - rates.cache_read_per_million_usd).max(0.0);
                tokens_rate_to_microdollars(row.cached_input_tokens, savings_rate)
            })
            .unwrap_or(0);

        totals.processed_tokens = totals.processed_tokens.saturating_add(processed_tokens);
        totals.cached_input_tokens = totals
            .cached_input_tokens
            .saturating_add(row.cached_input_tokens);
        totals.uncached_input_tokens = totals.uncached_input_tokens.saturating_add(uncached_input);
        totals.cache_creation_input_tokens = totals
            .cache_creation_input_tokens
            .saturating_add(row.cache_creation_input_tokens);
        totals.output_tokens = totals.output_tokens.saturating_add(row.output_tokens);
        totals.unpriced_tokens = totals.unpriced_tokens.saturating_add(unpriced_tokens);
        totals.total_cost_microdollars = totals
            .total_cost_microdollars
            .saturating_add(row_total_cost);
        totals.input_cost_microdollars = totals
            .input_cost_microdollars
            .saturating_add(row_input_cost);
        totals.cache_read_cost_microdollars = totals
            .cache_read_cost_microdollars
            .saturating_add(row_cache_read_cost);
        totals.cache_write_cost_microdollars = totals
            .cache_write_cost_microdollars
            .saturating_add(row_cache_write_cost);
        totals.output_cost_microdollars = totals
            .output_cost_microdollars
            .saturating_add(row_output_cost);
        totals.cache_savings_microdollars = totals
            .cache_savings_microdollars
            .saturating_add(row_cache_savings);

        let p_acc = provider_map
            .entry(meta.provider_id.clone())
            .or_insert_with(|| ProviderAcc {
                display_name: meta.provider_display_name.clone(),
                ..ProviderAcc::default()
            });
        p_acc.processed_tokens = p_acc.processed_tokens.saturating_add(processed_tokens);
        p_acc.cost_microdollars = p_acc.cost_microdollars.saturating_add(row_total_cost);
        p_acc.has_priced |= row_has_priced;
        p_acc.has_unpriced |= row_has_unpriced;

        let m_acc = model_map
            .entry((meta.provider_id.clone(), meta.model_id))
            .or_insert_with(|| ModelAcc {
                provider_display_name: meta.provider_display_name,
                model_display_name: meta.model_display_name,
                ..ModelAcc::default()
            });
        m_acc.processed_tokens = m_acc.processed_tokens.saturating_add(processed_tokens);
        m_acc.cost_microdollars = m_acc.cost_microdollars.saturating_add(row_total_cost);
        m_acc.has_priced |= row_has_priced;
        m_acc.has_unpriced |= row_has_unpriced;

        let cell = bucket_cells
            .entry(row.bucket_index)
            .or_default()
            .entry(meta.provider_id)
            .or_default();
        cell.cost_microdollars = cell.cost_microdollars.saturating_add(row_total_cost);
        cell.processed_tokens = cell.processed_tokens.saturating_add(processed_tokens);
    }

    totals.session_count = all_sessions.len() as u64;
    totals.turn_count = if query.turn_count > 0 {
        query.turn_count
    } else {
        total_usage_events
    };

    let mut by_provider: Vec<UsageProviderBreakdown> = provider_map
        .into_iter()
        .map(|(provider_id, acc)| {
            let pricing_known = acc.has_priced && !acc.has_unpriced;
            UsageProviderBreakdown {
                provider_id,
                display_name: acc.display_name,
                session_count: acc.sessions.len() as u64,
                processed_tokens: acc.processed_tokens,
                cost_microdollars: acc.cost_microdollars,
                pricing_known,
                cost_share_ratio: safe_share_ratio(
                    acc.cost_microdollars,
                    totals.total_cost_microdollars,
                ),
                token_share_ratio: safe_share_ratio(acc.processed_tokens, totals.processed_tokens),
            }
        })
        .collect();
    by_provider.sort_by(|a, b| {
        b.cost_microdollars
            .cmp(&a.cost_microdollars)
            .then_with(|| b.processed_tokens.cmp(&a.processed_tokens))
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });

    let mut by_model: Vec<UsageModelBreakdown> = model_map
        .into_iter()
        .map(|((provider_id, model_id), acc)| {
            let pricing_known = acc.has_priced && !acc.has_unpriced;
            UsageModelBreakdown {
                provider_id,
                provider_display_name: acc.provider_display_name,
                model_id,
                model_display_name: acc.model_display_name,
                session_count: acc.sessions.len() as u64,
                processed_tokens: acc.processed_tokens,
                cost_microdollars: acc.cost_microdollars,
                pricing_known,
                cost_share_ratio: safe_share_ratio(
                    acc.cost_microdollars,
                    totals.total_cost_microdollars,
                ),
                token_share_ratio: safe_share_ratio(acc.processed_tokens, totals.processed_tokens),
            }
        })
        .collect();
    by_model.sort_by(|a, b| {
        b.cost_microdollars
            .cmp(&a.cost_microdollars)
            .then_with(|| b.processed_tokens.cmp(&a.processed_tokens))
            .then_with(|| a.provider_id.cmp(&b.provider_id))
            .then_with(|| a.model_id.cmp(&b.model_id))
    });

    let (series_start, series_end) = if spec.is_all_time {
        let end = spec.end_bucket_idx;
        let start = min_observed_bucket
            .map(|min_b| min_b.max(end.saturating_sub(MAX_ALL_TIME_SERIES_DAYS - 1)))
            .unwrap_or(spec.start_bucket_idx)
            .min(end);
        (start, end)
    } else {
        (spec.start_bucket_idx, spec.end_bucket_idx)
    };

    let bucket_len =
        usize::try_from(series_end.saturating_sub(series_start).saturating_add(1)).unwrap_or(0);
    let mut daily_series = Vec::with_capacity(bucket_len);
    for bucket_idx in series_start..=series_end {
        let bucket_start_ms =
            local_bucket_start_utc_ms(bucket_idx, tz_offset_minutes, spec.granularity);
        let date_key = format_bucket_date_key(bucket_idx, spec.granularity);
        let mut total_cost_microdollars = 0u64;
        let mut total_processed_tokens = 0u64;
        let mut providers = Vec::new();
        if let Some(cell_map) = bucket_cells.remove(&bucket_idx) {
            for (provider_id, cell) in cell_map {
                total_cost_microdollars =
                    total_cost_microdollars.saturating_add(cell.cost_microdollars);
                total_processed_tokens =
                    total_processed_tokens.saturating_add(cell.processed_tokens);
                providers.push(UsageDailyProviderCell {
                    provider_id,
                    cost_microdollars: cell.cost_microdollars,
                    processed_tokens: cell.processed_tokens,
                });
            }
        }
        daily_series.push(UsageDailyPoint {
            date_key,
            bucket_start_ms,
            total_cost_microdollars,
            total_processed_tokens,
            providers,
        });
    }

    WindowAggregationOutput {
        window_totals: totals,
        by_provider,
        by_model,
        daily_series,
    }
}

/// 外部 CLI ローカルログから抽出した正規化使用量イベント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalUsageEvent {
    pub(crate) driver_id: String,
    pub(crate) session_id: String,
    pub(crate) model_id: String,
    pub(crate) timestamp_ms: u64,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cached_input_tokens: u64,
    pub(crate) cache_creation_input_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ExternalScanCacheKey {
    provider_id: &'static str,
    effective_dirs: Vec<PathBuf>,
    scan_since_bucket_min: u64,
}

struct ExternalScanCacheEntry {
    fetched_at_ms: u64,
    events: Arc<Vec<ExternalUsageEvent>>,
    codex_telemetry: Option<CodexLocalTelemetry>,
}

static EXTERNAL_SCAN_CACHE: OnceLock<Mutex<HashMap<ExternalScanCacheKey, ExternalScanCacheEntry>>> =
    OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AgyQuotaCacheKey {
    binary_override: Option<String>,
    home_dir: Option<String>,
}

struct AgyQuotaCacheEntry {
    fetched_at_ms: u64,
    ttl_ms: u64,
    windows: Option<Vec<UsageQuotaWindow>>,
}

static AGY_QUOTA_CACHE: OnceLock<Mutex<HashMap<AgyQuotaCacheKey, AgyQuotaCacheEntry>>> =
    OnceLock::new();

fn external_scan_cache() -> &'static Mutex<HashMap<ExternalScanCacheKey, ExternalScanCacheEntry>> {
    EXTERNAL_SCAN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn agy_quota_cache() -> &'static Mutex<HashMap<AgyQuotaCacheKey, AgyQuotaCacheEntry>> {
    AGY_QUOTA_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn agy_quota_fetch_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn claude_local_scan_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn codex_local_scan_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// SWR キャッシュ参照結果。
enum CacheLookup<T> {
    Fresh(T),
    Stale(T),
    Miss,
}

/// キー単位でバックグラウンド再検証タスクの多重起動を抑止するインフライト管理。
struct KeyedInFlight<K: Eq + std::hash::Hash + Clone + 'static> {
    active: Mutex<HashSet<K>>,
}

impl<K: Eq + std::hash::Hash + Clone + 'static> KeyedInFlight<K> {
    fn new() -> Self {
        Self {
            active: Mutex::new(HashSet::new()),
        }
    }

    fn try_acquire(&'static self, key: K) -> Option<KeyedInFlightGuard<K>> {
        let mut guard = self.active.lock().ok()?;
        if guard.insert(key.clone()) {
            Some(KeyedInFlightGuard {
                registry: self,
                key,
            })
        } else {
            None
        }
    }
}

struct KeyedInFlightGuard<K: Eq + std::hash::Hash + Clone + 'static> {
    registry: &'static KeyedInFlight<K>,
    key: K,
}

impl<K: Eq + std::hash::Hash + Clone + 'static> Drop for KeyedInFlightGuard<K> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.registry.active.lock() {
            guard.remove(&self.key);
        }
    }
}

fn external_scan_in_flight() -> &'static KeyedInFlight<ExternalScanCacheKey> {
    static IN_FLIGHT: OnceLock<KeyedInFlight<ExternalScanCacheKey>> = OnceLock::new();
    IN_FLIGHT.get_or_init(KeyedInFlight::new)
}

fn agy_quota_in_flight() -> &'static KeyedInFlight<AgyQuotaCacheKey> {
    static IN_FLIGHT: OnceLock<KeyedInFlight<AgyQuotaCacheKey>> = OnceLock::new();
    IN_FLIGHT.get_or_init(KeyedInFlight::new)
}

fn oauth_quota_in_flight() -> &'static KeyedInFlight<(&'static str, String)> {
    static IN_FLIGHT: OnceLock<KeyedInFlight<(&'static str, String)>> = OnceLock::new();
    IN_FLIGHT.get_or_init(KeyedInFlight::new)
}

/// 外部ログ走査キャッシュを SWR 判定で参照する。
/// 要求範囲を包含する（`scan_since_bucket_min` が同じかより古い）全エントリの中から最新のものを返す。
fn lookup_external_scan_cache(
    key: &ExternalScanCacheKey,
    now_ms: u64,
) -> CacheLookup<(Arc<Vec<ExternalUsageEvent>>, Option<CodexLocalTelemetry>)> {
    let Ok(guard) = external_scan_cache().lock() else {
        return CacheLookup::Miss;
    };
    let best = guard
        .iter()
        .filter(|(k, _)| {
            k.provider_id == key.provider_id
                && k.effective_dirs == key.effective_dirs
                && k.scan_since_bucket_min <= key.scan_since_bucket_min
        })
        .max_by_key(|(_, entry)| entry.fetched_at_ms)
        .map(|(_, entry)| entry);
    let Some(entry) = best else {
        return CacheLookup::Miss;
    };
    let age_ms = now_ms.saturating_sub(entry.fetched_at_ms);
    if age_ms < EXTERNAL_SCAN_CACHE_TTL_MS {
        CacheLookup::Fresh((Arc::clone(&entry.events), entry.codex_telemetry))
    } else if age_ms < EXTERNAL_SCAN_STALE_TTL_MS {
        CacheLookup::Stale((Arc::clone(&entry.events), entry.codex_telemetry))
    } else {
        CacheLookup::Miss
    }
}

/// デーモン起動直後に外部ログ走査・公式クォータキャッシュをバックグラウンド予熱する。
pub(crate) fn spawn_usage_warmup(
    state: Arc<AppState>,
    shutdown_rx: tokio::sync::watch::Receiver<Option<crate::ShutdownMode>>,
) -> tokio::task::JoinHandle<()> {
    spawn_cancellable_warmup(
        shutdown_rx,
        STARTUP_USAGE_WARMUP_DELAY,
        move || async move {
            warm_usage_caches(&state).await;
        },
    )
}

fn spawn_cancellable_warmup<F, Fut>(
    mut shutdown_rx: tokio::sync::watch::Receiver<Option<crate::ShutdownMode>>,
    delay: Duration,
    work: F,
) -> tokio::task::JoinHandle<()>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        if shutdown_rx.borrow().is_some() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown_rx.changed() => {
                return;
            }
        }
        if shutdown_rx.borrow().is_some() {
            return;
        }
        tokio::select! {
            _ = work() => {}
            _ = shutdown_rx.changed() => {}
        }
    })
}

async fn warm_usage_caches(state: &Arc<AppState>) {
    let now_ms = unix_time_ms();
    // 90 日分を 1 度予熱しておけば、24h / 7d / 30d / 90d のどの期間でも即座にヒットする。
    let scan_since_ms = now_ms.saturating_sub(MAX_EXTERNAL_SCAN_LOOKBACK_MS);

    let claude_conn = state
        .storage
        .get_provider_connection("claude-cli")
        .await
        .ok()
        .flatten();
    let claude_usage_enabled = claude_conn.as_ref().is_none_or(|c| c.usage_access_enabled);
    let claude_home_override = claude_conn.and_then(|c| c.home_dir);

    let codex_conn = state
        .storage
        .get_provider_connection("acp:codex")
        .await
        .ok()
        .flatten();
    let codex_usage_enabled = codex_conn.as_ref().is_none_or(|c| c.usage_access_enabled);
    let codex_home_override = codex_conn.and_then(|c| c.home_dir);

    let agy_conn = state
        .storage
        .get_provider_connection("acp:agy")
        .await
        .ok()
        .flatten();
    let agy_enabled = agy_conn
        .as_ref()
        .is_none_or(|c| c.enabled && c.usage_access_enabled);
    let agy_binary_override = agy_conn.as_ref().and_then(|c| c.binary_path.clone());
    let agy_home_override = agy_conn.and_then(|c| c.home_dir);

    let allow_remote_probe = state.allow_remote_usage_probe && remote_quota_probe_allowed();

    let claude_scan_fut = async {
        if !claude_usage_enabled {
            return;
        }
        let dirs = resolve_claude_projects_dirs(claude_home_override.as_deref());
        if dirs.is_empty() {
            return;
        }
        let key = ExternalScanCacheKey {
            provider_id: "claude-cli",
            effective_dirs: dirs.clone(),
            scan_since_bucket_min: scan_since_ms / 60_000,
        };
        let _ = refresh_claude_local_usage(key, dirs, scan_since_ms, now_ms, false).await;
    };

    let codex_scan_fut = async {
        if !codex_usage_enabled {
            return;
        }
        let dirs = resolve_codex_sessions_dirs(codex_home_override.as_deref());
        if dirs.is_empty() {
            return;
        }
        let key = ExternalScanCacheKey {
            provider_id: "acp:codex",
            effective_dirs: dirs.clone(),
            scan_since_bucket_min: scan_since_ms / 60_000,
        };
        let _ = refresh_codex_local_usage(key, dirs, scan_since_ms, now_ms, false).await;
    };

    let agy_probe_fut = async {
        if !agy_enabled || !allow_remote_probe {
            return;
        }
        let _ = probe_agy_quota_windows_cached(
            agy_binary_override.as_deref(),
            agy_home_override.as_deref(),
            now_ms,
            false,
        )
        .await;
    };

    let claude_quota_fut = async {
        if !claude_usage_enabled || !allow_remote_probe {
            return;
        }
        let _ =
            fetch_claude_oauth_quota_cached(claude_home_override.as_deref(), now_ms, false).await;
    };

    let codex_quota_fut = async {
        if !codex_usage_enabled || !allow_remote_probe {
            return;
        }
        let _ = fetch_codex_wham_quota_cached(codex_home_override.as_deref(), now_ms, false).await;
    };

    tokio::join!(
        claude_scan_fut,
        codex_scan_fut,
        agy_probe_fut,
        claude_quota_fut,
        codex_quota_fut
    );
}

/// 外部 CLI ログ走査の開始時刻を算出する（`min(period_start_ms, now - 7d)`、最大 90 日前まで）。
fn compute_external_scan_since_ms(now_ms: u64, period_start_ms: u64) -> u64 {
    let ninety_days_ago = now_ms.saturating_sub(MAX_EXTERNAL_SCAN_LOOKBACK_MS);
    let seven_days_ago = now_ms.saturating_sub(ROLLING_7D_MS);
    period_start_ms.min(seven_days_ago).max(ninety_days_ago)
}

fn parse_ascii_digits<T: std::str::FromStr>(slice: &str) -> Option<T> {
    if slice.is_empty() || !slice.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    slice.parse().ok()
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// RFC3339 日時文字列を UTC Unix ミリ秒へ軽量変換する（外部クレート非依存）。
pub(crate) fn parse_rfc3339_to_epoch_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }

    let year: i64 = parse_ascii_digits(s.get(0..4)?)?;
    let month: u32 = parse_ascii_digits(s.get(5..7)?)?;
    let day: u32 = parse_ascii_digits(s.get(8..10)?)?;
    let hour: i64 = parse_ascii_digits(s.get(11..13)?)?;
    let minute: i64 = parse_ascii_digits(s.get(14..16)?)?;
    let raw_second: i64 = parse_ascii_digits(s.get(17..19)?)?;

    let max_day = days_in_month(year, month);
    if !(1970..=9999).contains(&year)
        || max_day == 0
        || !(1..=max_day).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&raw_second)
    {
        return None;
    }
    let second = raw_second.min(59);

    let mut idx = 19usize;
    let mut millis: i64 = 0;
    if idx < bytes.len() && bytes[idx] == b'.' {
        idx += 1;
        let frac_start = idx;
        let mut scale = 100i64;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            if scale > 0 {
                millis += i64::from(bytes[idx] - b'0') * scale;
                scale /= 10;
            }
            idx += 1;
        }
        if idx == frac_start {
            return None;
        }
    }

    let tz_str = s.get(idx..)?;
    let tz_offset_secs: i64 = if tz_str == "Z" || tz_str == "z" {
        0
    } else {
        let rest = tz_str
            .strip_prefix('+')
            .or_else(|| tz_str.strip_prefix('-'))?;
        let sign: i64 = if tz_str.starts_with('-') { -1 } else { 1 };
        let (tz_h, tz_m) = if rest.len() == 5 && rest.as_bytes()[2] == b':' {
            (
                parse_ascii_digits::<i64>(rest.get(0..2)?)?,
                parse_ascii_digits::<i64>(rest.get(3..5)?)?,
            )
        } else if rest.len() == 4 {
            (
                parse_ascii_digits::<i64>(rest.get(0..2)?)?,
                parse_ascii_digits::<i64>(rest.get(2..4)?)?,
            )
        } else {
            return None;
        };
        if !(0..=23).contains(&tz_h) || !(0..=59).contains(&tz_m) {
            return None;
        }
        sign * (tz_h * 3600 + tz_m * 60)
    };

    let days = days_from_civil(year, month, day);
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(tz_offset_secs)?;
    let total_ms = total_secs.checked_mul(1_000)?.checked_add(millis)?;
    u64::try_from(total_ms).ok()
}

fn system_time_to_epoch_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn parse_timestamp_value_ms(val: &serde_json::Value) -> Option<u64> {
    if let Some(s) = val.as_str() {
        parse_rfc3339_to_epoch_ms(s)
    } else {
        normalize_epoch_to_ms(val)
    }
}

/// シンボリックリンクをスキップしつつ、更新時刻フィルタ付きで `.jsonl` ファイルを新しい順に収集する。
fn collect_jsonl_files_bounded(
    roots: &[PathBuf],
    max_depth: usize,
    min_mtime_ms: u64,
    prefix_filter: Option<&str>,
    max_files: usize,
) -> Vec<(SystemTime, PathBuf)> {
    let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut scanned_dirs = 0usize;
    let mut scanned_entries = 0usize;
    const MAX_WALK_DIRS: usize = 1024;
    const MAX_WALK_ENTRIES: usize = 8192;

    #[allow(clippy::too_many_arguments)]
    fn walk(
        dir: &Path,
        depth: usize,
        max_depth: usize,
        min_mtime_ms: u64,
        prefix_filter: Option<&str>,
        scanned_dirs: &mut usize,
        scanned_entries: &mut usize,
        out: &mut Vec<(SystemTime, PathBuf)>,
    ) {
        if depth > max_depth
            || *scanned_dirs >= MAX_WALK_DIRS
            || *scanned_entries >= MAX_WALK_ENTRIES
        {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return;
        }
        *scanned_dirs += 1;
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<std::fs::DirEntry> = read_dir.flatten().collect();
        entries.sort_by_key(|a| std::cmp::Reverse(a.file_name()));

        for entry in entries {
            if *scanned_dirs >= MAX_WALK_DIRS || *scanned_entries >= MAX_WALK_ENTRIES {
                break;
            }
            *scanned_entries += 1;
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                walk(
                    &path,
                    depth + 1,
                    max_depth,
                    min_mtime_ms,
                    prefix_filter,
                    scanned_dirs,
                    scanned_entries,
                    out,
                );
            } else if file_type.is_file() {
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !name.ends_with(".jsonl") {
                    continue;
                }
                if let Some(prefix) = prefix_filter
                    && !name.starts_with(prefix)
                {
                    continue;
                }
                let Ok(fmeta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if fmeta.file_type().is_symlink() {
                    continue;
                }
                let modified = fmeta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if system_time_to_epoch_ms(modified) >= min_mtime_ms {
                    out.push((modified, path));
                }
            }
        }
    }

    for root in roots {
        walk(
            root,
            0,
            max_depth,
            min_mtime_ms,
            prefix_filter,
            &mut scanned_dirs,
            &mut scanned_entries,
            &mut candidates,
        );
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    candidates.truncate(max_files);
    candidates
}

fn discard_until_newline<R: BufRead>(reader: &mut R) -> std::io::Result<u64> {
    let mut discarded = 0u64;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            reader.consume(take);
            discarded = discarded.saturating_add(take as u64);
            break;
        }
        let len = buf.len();
        reader.consume(len);
        discarded = discarded.saturating_add(len as u64);
    }
    Ok(discarded)
}

fn read_line_capped<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_line_bytes: usize,
) -> std::io::Result<(u64, bool)> {
    out.clear();
    let mut consumed = 0u64;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok((consumed, false));
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len().saturating_add(take) > max_line_bytes {
                reader.consume(take);
                consumed = consumed.saturating_add(take as u64);
                out.clear();
                return Ok((consumed, true));
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            consumed = consumed.saturating_add(take as u64);
            return Ok((consumed, false));
        }
        let len = buf.len();
        if out.len().saturating_add(len) > max_line_bytes {
            reader.consume(len);
            consumed = consumed.saturating_add(len as u64);
            out.clear();
            let rest = discard_until_newline(reader)?;
            consumed = consumed.saturating_add(rest);
            return Ok((consumed, true));
        }
        out.extend_from_slice(buf);
        reader.consume(len);
        consumed = consumed.saturating_add(len as u64);
    }
}

/// ファイルを末尾最大 `max_file_bytes`・総上限 `remaining_total_bytes` 内で安全にストリーム行読込する。
/// 途中シークした場合は先頭の途切れ行をゼロアロケーションで破棄し、`MAX_LINE_BYTES` 超の単一行もスキップする。
/// 戻り値は `(sought_mid_file, bytes_read)`。
fn stream_jsonl_lines_bounded<F>(
    path: &Path,
    max_file_bytes: u64,
    remaining_total_bytes: &mut u64,
    on_line: F,
) -> (bool, u64)
where
    F: FnMut(bool, usize, &str),
{
    stream_jsonl_lines_bounded_with_line_cap(
        path,
        max_file_bytes,
        MAX_LINE_BYTES,
        remaining_total_bytes,
        on_line,
    )
}

fn stream_jsonl_lines_bounded_with_line_cap<F>(
    path: &Path,
    max_file_bytes: u64,
    max_line_bytes: usize,
    remaining_total_bytes: &mut u64,
    mut on_line: F,
) -> (bool, u64)
where
    F: FnMut(bool, usize, &str),
{
    if *remaining_total_bytes == 0 || max_file_bytes == 0 || max_line_bytes == 0 {
        return (false, 0);
    }
    let Ok(sym_meta) = std::fs::symlink_metadata(path) else {
        return (false, 0);
    };
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return (false, 0);
    }
    let Ok(mut file) = File::open(path) else {
        return (false, 0);
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return (false, 0);
    };
    if len == 0 {
        return (false, 0);
    }

    let allowed = len.min(max_file_bytes).min(*remaining_total_bytes);
    if allowed == 0 {
        return (false, 0);
    }
    let sought_mid_file = len > allowed;
    if sought_mid_file && file.seek(SeekFrom::Start(len - allowed)).is_err() {
        return (false, 0);
    }

    let mut reader = BufReader::with_capacity(64 * 1024, file.take(allowed));
    let mut raw_buf = Vec::with_capacity(4096);
    let mut bytes_read = 0u64;

    if sought_mid_file {
        match discard_until_newline(&mut reader) {
            Ok(n) => {
                bytes_read = bytes_read.saturating_add(n);
            }
            Err(_) => {
                *remaining_total_bytes = remaining_total_bytes.saturating_sub(bytes_read);
                return (true, bytes_read);
            }
        }
    }

    let mut line_idx = 0usize;
    loop {
        match read_line_capped(&mut reader, &mut raw_buf, max_line_bytes) {
            Ok((0, _)) | Err(_) => break,
            Ok((n, exceeded)) => {
                bytes_read = bytes_read.saturating_add(n);
                if !exceeded {
                    let line_str = String::from_utf8_lossy(&raw_buf);
                    let trimmed = line_str.trim();
                    if !trimmed.is_empty() && trimmed.starts_with('{') {
                        on_line(sought_mid_file, line_idx, trimmed);
                    }
                }
                line_idx = line_idx.saturating_add(1);
            }
        }
    }

    *remaining_total_bytes = remaining_total_bytes.saturating_sub(bytes_read);
    (sought_mid_file, bytes_read)
}

/// Claude Code の `projects/` ディレクトリ一覧を解決する。
fn resolve_claude_projects_dirs(home_dir_override: Option<&str>) -> Vec<PathBuf> {
    if let Some(raw_home) = home_dir_override.map(str::trim).filter(|s| !s.is_empty()) {
        // home_dir 上書き時は指定ディレクトリのみをスキャンし、個人 ~/.claude/projects との混在を防ぐ。
        return vec![expand_tilde_path(raw_home).join("projects")];
    }
    if let Ok(cfg_dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = cfg_dir.trim();
        if !trimmed.is_empty() {
            return vec![expand_tilde_path(trimmed).join("projects")];
        }
    }
    nexum_drivers::runtime_override::current_home_dir()
        .map(|home| vec![home.join(".claude").join("projects")])
        .unwrap_or_default()
}

/// Codex CLI の `sessions/` ディレクトリ一覧を解決する。
fn resolve_codex_sessions_dirs(home_dir_override: Option<&str>) -> Vec<PathBuf> {
    if let Some(raw_home) = home_dir_override.map(str::trim).filter(|s| !s.is_empty()) {
        // home_dir 上書き時は指定ディレクトリのみをスキャンし、個人 ~/.codex/sessions との混在を防ぐ。
        return vec![expand_tilde_path(raw_home).join("sessions")];
    }
    default_codex_sessions_dirs()
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawTimestamp {
    Str(String),
    U64(u64),
    I64(i64),
    F64(f64),
    Other(serde::de::IgnoredAny),
}

impl RawTimestamp {
    fn to_epoch_ms(&self) -> Option<u64> {
        match self {
            Self::Str(s) => parse_rfc3339_to_epoch_ms(s),
            Self::U64(u) => normalize_epoch_u64_to_ms(*u),
            Self::I64(i) => u64::try_from(*i).ok().and_then(normalize_epoch_u64_to_ms),
            Self::F64(f) => {
                if !f.is_finite() || *f <= 0.0 {
                    None
                } else {
                    normalize_epoch_u64_to_ms(f.round() as u64)
                }
            }
            Self::Other(_) => None,
        }
    }
}

fn deserialize_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum AnyVal {
        F64(f64),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Option::<AnyVal>::deserialize(deserializer)? {
        Some(AnyVal::F64(v)) => Some(v),
        _ => None,
    })
}

fn deserialize_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum AnyVal {
        U64(u64),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Option::<AnyVal>::deserialize(deserializer)? {
        Some(AnyVal::U64(v)) => Some(v),
        _ => None,
    })
}

#[derive(Deserialize)]
struct ClaudeUsageFields {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    output_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    cache_read_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    cache_creation_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ClaudeMessageFields {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    usage: Option<ClaudeUsageFields>,
}

#[derive(Deserialize)]
struct ClaudeLogLine {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
    #[serde(rename = "requestId", default)]
    request_id: Option<String>,
    #[serde(default)]
    timestamp: Option<RawTimestamp>,
    #[serde(default)]
    message: Option<ClaudeMessageFields>,
}

#[derive(Deserialize)]
struct CodexRawTokenUsage {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    cached_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    cache_write_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    output_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    reasoning_output_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    total_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CodexTokenCountInfo {
    #[serde(default)]
    total_token_usage: Option<CodexRawTokenUsage>,
    #[serde(default)]
    last_token_usage: Option<CodexRawTokenUsage>,
}

#[derive(Deserialize)]
struct CodexCollaborationSettings {
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct CodexCollaborationMode {
    #[serde(default)]
    settings: Option<CodexCollaborationSettings>,
}

#[derive(Deserialize)]
struct CodexRawRateLimitWindow {
    #[serde(default, deserialize_with = "deserialize_opt_f64")]
    used_percent: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    window_minutes: Option<u64>,
    #[serde(default)]
    resets_at: Option<RawTimestamp>,
}

#[derive(Deserialize)]
struct CodexRateLimitsPayload {
    #[serde(default)]
    primary: Option<CodexRawRateLimitWindow>,
    #[serde(default)]
    secondary: Option<CodexRawRateLimitWindow>,
}

#[derive(Deserialize)]
struct CodexPayloadFields {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    collaboration_mode: Option<CodexCollaborationMode>,
    #[serde(default)]
    info: Option<CodexTokenCountInfo>,
    #[serde(default)]
    rate_limits: Option<CodexRateLimitsPayload>,
}

#[derive(Deserialize)]
struct CodexLogLine {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    timestamp: Option<RawTimestamp>,
    #[serde(default)]
    payload: Option<CodexPayloadFields>,
}

fn is_ascii_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Codex `rollout-...-<uuid>.jsonl` ファイル名から末尾 UUID を抽出する（なければ stem 全体）。
fn extract_codex_fallback_session_id(path: &Path) -> String {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return "codex-local".to_owned();
    };
    if stem.len() == 36 && is_ascii_uuid(stem) {
        return stem.to_owned();
    }
    if stem.len() > 37 {
        let split_idx = stem.len() - 36;
        if stem.as_bytes().get(split_idx - 1) == Some(&b'-')
            && let Some(candidate) = stem.get(split_idx..)
            && is_ascii_uuid(candidate)
        {
            return candidate.to_owned();
        }
    }
    stem.to_owned()
}

/// Claude Code ローカル `.jsonl` 群から正規化使用量イベントを抽出する（ストリーミング重複を排除）。
pub(crate) fn scan_claude_projects_dirs(
    dirs: &[PathBuf],
    scan_since_ms: u64,
) -> Vec<ExternalUsageEvent> {
    scan_claude_projects_dirs_with_limits(
        dirs,
        scan_since_ms,
        MAX_FILES_PER_PROVIDER,
        MAX_TAIL_BYTES_PER_FILE,
        MAX_TOTAL_BYTES_PER_PROVIDER,
    )
}

fn scan_claude_projects_dirs_with_limits(
    dirs: &[PathBuf],
    scan_since_ms: u64,
    max_files: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
) -> Vec<ExternalUsageEvent> {
    let files = collect_jsonl_files_bounded(dirs, 4, scan_since_ms, None, max_files);
    let mut remaining_total_bytes = max_total_bytes;
    let mut deduped: HashMap<(String, String), ExternalUsageEvent> = HashMap::new();

    for (file_idx, (modified, path)) in files.into_iter().enumerate() {
        if remaining_total_bytes == 0 {
            break;
        }
        let fallback_ts_ms = system_time_to_epoch_ms(modified);
        let fallback_session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("claude-local")
            .to_owned();

        stream_jsonl_lines_bounded(
            &path,
            max_file_bytes,
            &mut remaining_total_bytes,
            |_sought_mid_file, line_idx, line| {
                if !line.contains("\"assistant\"") || !line.contains("\"usage\"") {
                    return;
                }
                let Ok(parsed) = serde_json::from_str::<ClaudeLogLine>(line) else {
                    return;
                };
                if parsed.kind.as_deref() != Some("assistant") {
                    return;
                }
                let Some(message) = parsed.message else {
                    return;
                };
                let Some(usage) = message.usage else {
                    return;
                };

                let input_tokens = usage.input_tokens.unwrap_or(0);
                let output_tokens = usage.output_tokens.unwrap_or(0);
                let cached_input_tokens = usage.cache_read_input_tokens.unwrap_or(0);
                let cache_creation_input_tokens = usage.cache_creation_input_tokens.unwrap_or(0);
                let total = input_tokens
                    .saturating_add(output_tokens)
                    .saturating_add(cached_input_tokens)
                    .saturating_add(cache_creation_input_tokens);
                if total == 0 {
                    return;
                }

                let session_id = parsed
                    .session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| fallback_session_id.clone());

                let timestamp_ms = parsed
                    .timestamp
                    .as_ref()
                    .and_then(RawTimestamp::to_epoch_ms)
                    .unwrap_or(fallback_ts_ms);
                if timestamp_ms < scan_since_ms {
                    return;
                }

                let model_id = message
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("claude")
                    .to_owned();

                let msg_key = message
                    .id
                    .as_deref()
                    .or(parsed.request_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("f{file_idx}:line:{line_idx}"));

                let candidate = ExternalUsageEvent {
                    driver_id: "claude-cli".to_owned(),
                    session_id: session_id.clone(),
                    model_id,
                    timestamp_ms,
                    input_tokens,
                    output_tokens,
                    cached_input_tokens,
                    cache_creation_input_tokens,
                };

                let key = (session_id, msg_key);
                match deduped.get_mut(&key) {
                    Some(existing) => {
                        let existing_total = existing
                            .input_tokens
                            .saturating_add(existing.output_tokens)
                            .saturating_add(existing.cached_input_tokens)
                            .saturating_add(existing.cache_creation_input_tokens);
                        if total > existing_total
                            || (total == existing_total && timestamp_ms > existing.timestamp_ms)
                        {
                            *existing = candidate;
                        }
                    }
                    None => {
                        deduped.insert(key, candidate);
                    }
                }
            },
        );
    }

    deduped.into_values().collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CodexTokenCounts {
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_input_tokens: u64,
    output_tokens: u64,
}

impl CodexTokenCounts {
    fn sum(self) -> u64 {
        self.input_tokens
            .saturating_add(self.cached_input_tokens)
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.output_tokens)
    }

    fn saturating_delta(self, prev: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_sub(prev.input_tokens),
            cached_input_tokens: self
                .cached_input_tokens
                .saturating_sub(prev.cached_input_tokens),
            cache_creation_input_tokens: self
                .cache_creation_input_tokens
                .saturating_sub(prev.cache_creation_input_tokens),
            output_tokens: self.output_tokens.saturating_sub(prev.output_tokens),
        }
    }
}

fn parse_codex_token_counts(raw: &CodexRawTokenUsage) -> CodexTokenCounts {
    let mut input_tokens = raw.input_tokens.unwrap_or(0);
    let cached_input_tokens = raw.cached_input_tokens.unwrap_or(0);
    let cache_creation_input_tokens = raw
        .cache_write_input_tokens
        .or(raw.cache_creation_input_tokens)
        .unwrap_or(0);
    let raw_output = raw.output_tokens.unwrap_or(0);
    let reasoning_output = raw.reasoning_output_tokens.unwrap_or(0);
    let output_tokens = if raw_output > 0 {
        raw_output
    } else {
        reasoning_output
    };

    let detailed_sum = input_tokens
        .saturating_add(cached_input_tokens)
        .saturating_add(cache_creation_input_tokens)
        .saturating_add(output_tokens);
    if detailed_sum == 0 {
        let total_tokens = raw.total_tokens.unwrap_or(0);
        if total_tokens > 0 {
            // Codex v0.174+ のように内訳が 0 で total_tokens のみ非ゼロのログを input_tokens に計上する。
            input_tokens = total_tokens;
        }
    }

    CodexTokenCounts {
        input_tokens,
        cached_input_tokens,
        cache_creation_input_tokens,
        output_tokens,
    }
}

/// Codex CLI ローカル `rollout-*.jsonl` 群から実トークン使用量と最新レートリミットを同時抽出する。
pub(crate) fn scan_codex_sessions_dirs(
    dirs: &[PathBuf],
    scan_since_ms: u64,
    now_ms: u64,
) -> (Vec<ExternalUsageEvent>, Option<CodexLocalTelemetry>) {
    scan_codex_sessions_dirs_with_limits(
        dirs,
        scan_since_ms,
        now_ms,
        MAX_FILES_PER_PROVIDER,
        MAX_TAIL_BYTES_PER_FILE,
        MAX_TOTAL_BYTES_PER_PROVIDER,
    )
}

fn scan_codex_sessions_dirs_with_limits(
    dirs: &[PathBuf],
    scan_since_ms: u64,
    now_ms: u64,
    max_files: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
) -> (Vec<ExternalUsageEvent>, Option<CodexLocalTelemetry>) {
    let files = collect_jsonl_files_bounded(
        dirs,
        CODEX_MAX_SCAN_DEPTH,
        scan_since_ms,
        Some("rollout-"),
        max_files,
    );
    let telemetry = read_codex_local_telemetry_from_files(&files, now_ms);
    let mut remaining_total_bytes = max_total_bytes;
    let mut events = Vec::new();

    for (modified, path) in files {
        if remaining_total_bytes == 0 {
            break;
        }
        let fallback_ts_ms = system_time_to_epoch_ms(modified);
        let fallback_session_id = extract_codex_fallback_session_id(&path);

        let mut session_id = fallback_session_id;
        let mut current_model = "codex".to_owned();
        let mut prev_total: Option<CodexTokenCounts> = None;
        let mut file_events: Vec<ExternalUsageEvent> = Vec::new();

        let _ = stream_jsonl_lines_bounded(
            &path,
            max_file_bytes,
            &mut remaining_total_bytes,
            |sought_mid_file, _line_idx, line| {
                if !line.contains("\"token_count\"")
                    && !line.contains("\"session_meta\"")
                    && !line.contains("\"turn_context\"")
                {
                    return;
                }
                let Ok(parsed) = serde_json::from_str::<CodexLogLine>(line) else {
                    return;
                };
                let Some(kind) = parsed.kind.as_deref() else {
                    return;
                };
                match kind {
                    "session_meta" => {
                        if let Some(payload) = parsed.payload {
                            if let Some(id) = payload
                                .id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                session_id = id.to_owned();
                            }
                            if let Some(m) = payload
                                .model
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                current_model = m.to_owned();
                            }
                        }
                    }
                    "turn_context" => {
                        if let Some(payload) = parsed.payload
                            && let Some(m) = payload
                                .model
                                .as_deref()
                                .or_else(|| {
                                    payload
                                        .collaboration_mode
                                        .as_ref()
                                        .and_then(|c| c.settings.as_ref())
                                        .and_then(|s| s.model.as_deref())
                                })
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        {
                            current_model = m.to_owned();
                        }
                    }
                    "event_msg" => {
                        let Some(payload) = parsed.payload else {
                            return;
                        };
                        if payload.kind.as_deref() != Some("token_count") {
                            return;
                        }
                        let Some(info) = payload.info else {
                            return;
                        };
                        let timestamp_ms = parsed
                            .timestamp
                            .as_ref()
                            .and_then(RawTimestamp::to_epoch_ms)
                            .unwrap_or(fallback_ts_ms);

                        let delta = if let Some(total_raw) = info.total_token_usage.as_ref() {
                            let cur = parse_codex_token_counts(total_raw);
                            if cur.sum() == 0 {
                                return;
                            }
                            match prev_total {
                                Some(prev) => {
                                    let d = cur.saturating_delta(prev);
                                    if d.sum() == 0 {
                                        return;
                                    }
                                    prev_total = Some(cur);
                                    d
                                }
                                None => {
                                    prev_total = Some(cur);
                                    if sought_mid_file {
                                        info.last_token_usage
                                            .as_ref()
                                            .map(parse_codex_token_counts)
                                            .filter(|c| c.sum() > 0)
                                            .unwrap_or(cur)
                                    } else {
                                        cur
                                    }
                                }
                            }
                        } else if let Some(last_raw) = info.last_token_usage.as_ref() {
                            let c = parse_codex_token_counts(last_raw);
                            if c.sum() == 0 {
                                return;
                            }
                            c
                        } else {
                            return;
                        };

                        if timestamp_ms >= scan_since_ms {
                            file_events.push(ExternalUsageEvent {
                                driver_id: "acp:codex".to_owned(),
                                session_id: session_id.clone(),
                                model_id: current_model.clone(),
                                timestamp_ms,
                                input_tokens: delta.input_tokens,
                                output_tokens: delta.output_tokens,
                                cached_input_tokens: delta.cached_input_tokens,
                                cache_creation_input_tokens: delta.cache_creation_input_tokens,
                            });
                        }
                    }
                    _ => {}
                }
            },
        );

        // session_meta がファイル中盤で出現した場合も同一セッション ID へ揃える。
        for ev in &mut file_events {
            ev.session_id = session_id.clone();
        }
        events.extend(file_events);
    }

    (events, telemetry)
}

async fn refresh_claude_local_usage(
    key: ExternalScanCacheKey,
    dirs: Vec<PathBuf>,
    scan_since_ms: u64,
    now_ms: u64,
    force_refresh: bool,
) -> Arc<Vec<ExternalUsageEvent>> {
    let _singleflight = claude_local_scan_lock().lock().await;
    if !force_refresh
        && let CacheLookup::Fresh((events, _)) = lookup_external_scan_cache(&key, now_ms)
    {
        return events;
    }

    let events =
        tokio::task::spawn_blocking(move || scan_claude_projects_dirs(&dirs, scan_since_ms))
            .await
            .unwrap_or_default();
    let arc_events = Arc::new(events);

    if let Ok(mut guard) = external_scan_cache().lock() {
        if guard.len() >= EXTERNAL_SCAN_CACHE_MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(
            key,
            ExternalScanCacheEntry {
                fetched_at_ms: now_ms,
                events: Arc::clone(&arc_events),
                codex_telemetry: None,
            },
        );
    }
    arc_events
}

async fn scan_claude_local_usage_cached(
    dirs: Vec<PathBuf>,
    scan_since_ms: u64,
    now_ms: u64,
    force_refresh: bool,
) -> Arc<Vec<ExternalUsageEvent>> {
    if dirs.is_empty() {
        return Arc::new(Vec::new());
    }
    let key = ExternalScanCacheKey {
        provider_id: "claude-cli",
        effective_dirs: dirs.clone(),
        scan_since_bucket_min: scan_since_ms / 60_000,
    };

    if !force_refresh {
        match lookup_external_scan_cache(&key, now_ms) {
            CacheLookup::Fresh((events, _)) => return events,
            CacheLookup::Stale((events, _)) => {
                if let Some(guard) = external_scan_in_flight().try_acquire(key.clone()) {
                    tokio::spawn(async move {
                        let _guard = guard;
                        let _ = refresh_claude_local_usage(key, dirs, scan_since_ms, now_ms, false)
                            .await;
                    });
                }
                return events;
            }
            CacheLookup::Miss => {
                let handle = tokio::spawn(async move {
                    refresh_claude_local_usage(key, dirs, scan_since_ms, now_ms, false).await
                });
                return match tokio::time::timeout(
                    Duration::from_millis(COLD_USAGE_PROBE_WAIT_MS),
                    handle,
                )
                .await
                {
                    Ok(Ok(events)) => events,
                    _ => Arc::new(Vec::new()),
                };
            }
        }
    }

    refresh_claude_local_usage(key, dirs, scan_since_ms, now_ms, true).await
}

async fn refresh_codex_local_usage(
    key: ExternalScanCacheKey,
    dirs: Vec<PathBuf>,
    scan_since_ms: u64,
    now_ms: u64,
    force_refresh: bool,
) -> (Arc<Vec<ExternalUsageEvent>>, Option<CodexLocalTelemetry>) {
    let _singleflight = codex_local_scan_lock().lock().await;
    if !force_refresh && let CacheLookup::Fresh(cached) = lookup_external_scan_cache(&key, now_ms) {
        return cached;
    }

    let (events, telemetry) =
        tokio::task::spawn_blocking(move || scan_codex_sessions_dirs(&dirs, scan_since_ms, now_ms))
            .await
            .unwrap_or_default();
    let arc_events = Arc::new(events);

    if let Ok(mut guard) = external_scan_cache().lock() {
        if guard.len() >= EXTERNAL_SCAN_CACHE_MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(
            key,
            ExternalScanCacheEntry {
                fetched_at_ms: now_ms,
                events: Arc::clone(&arc_events),
                codex_telemetry: telemetry,
            },
        );
    }
    (arc_events, telemetry)
}

async fn scan_codex_local_usage_cached(
    dirs: Vec<PathBuf>,
    scan_since_ms: u64,
    now_ms: u64,
    force_refresh: bool,
) -> (Arc<Vec<ExternalUsageEvent>>, Option<CodexLocalTelemetry>) {
    if dirs.is_empty() {
        return (Arc::new(Vec::new()), None);
    }
    let key = ExternalScanCacheKey {
        provider_id: "acp:codex",
        effective_dirs: dirs.clone(),
        scan_since_bucket_min: scan_since_ms / 60_000,
    };

    if !force_refresh {
        match lookup_external_scan_cache(&key, now_ms) {
            CacheLookup::Fresh(cached) => return cached,
            CacheLookup::Stale(cached) => {
                if let Some(guard) = external_scan_in_flight().try_acquire(key.clone()) {
                    tokio::spawn(async move {
                        let _guard = guard;
                        let _ = refresh_codex_local_usage(key, dirs, scan_since_ms, now_ms, false)
                            .await;
                    });
                }
                return cached;
            }
            CacheLookup::Miss => {
                let handle = tokio::spawn(async move {
                    refresh_codex_local_usage(key, dirs, scan_since_ms, now_ms, false).await
                });
                return match tokio::time::timeout(
                    Duration::from_millis(COLD_USAGE_PROBE_WAIT_MS),
                    handle,
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    _ => (Arc::new(Vec::new()), None),
                };
            }
        }
    }

    refresh_codex_local_usage(key, dirs, scan_since_ms, now_ms, true).await
}

async fn drain_pipe_bounded<R>(mut stream: R, max_bytes: usize) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < max_bytes {
                    let remaining = max_bytes - out.len();
                    out.extend_from_slice(&chunk[..n.min(remaining)]);
                }
            }
        }
    }
    out
}

/// `agy usage --json` の出力を柔軟に解析し、Antigravity 公式クォータ枠へ変換する。
///
/// 公式の `groups[].buckets[]` スキーマ（camelCase / snake_case、ラッパー形式を含む）に加えて、
/// 既存のフラット配列・名前付きオブジェクト形式および前後にログ行が混ざる stdout / NDJSON にも対応する。
pub(crate) fn parse_agy_usage_json(raw: &str, now_ms: u64) -> Option<Vec<UsageQuotaWindow>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return parse_agy_usage_value(&val, now_ms);
    }

    // NDJSON や単一行 JSON の前後ログ行を含む出力を優先的に検査する。
    for line in trimmed.lines() {
        let candidate = line.trim();
        if !(candidate.starts_with('{') || candidate.starts_with('[')) {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(candidate)
            && let Some(windows) = parse_agy_usage_value(&val, now_ms)
        {
            return Some(windows);
        }
    }

    // 複数行 JSON の前後に非 JSON ログ行がある出力から最初の有効なクォータ JSON を抽出する。
    // まず行頭が `{` / `[` の候補を優先走査し、タイムスタンプ付きログ行内の `[...]` 等で試行上限を消費しないようにする。
    let mut skip_until = 0usize;
    let mut line_attempts = 0usize;
    let mut line_start = 0usize;
    for raw_line in trimmed.split_inclusive('\n') {
        let leading_ws = raw_line.len() - raw_line.trim_start().len();
        let offset = line_start + leading_ws;
        line_start += raw_line.len();
        if offset < skip_until {
            continue;
        }
        let rest = &trimmed[offset..];
        if !(rest.starts_with('{') || rest.starts_with('[')) {
            continue;
        }
        line_attempts += 1;
        if line_attempts > 128 {
            break;
        }
        let mut de = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
        if let Some(Ok(val)) = de.next() {
            if let Some(windows) = parse_agy_usage_value(&val, now_ms) {
                return Some(windows);
            }
            skip_until = offset.saturating_add(de.byte_offset().max(1));
        }
    }

    // 行頭走査で見つからない場合は、行中に埋め込まれた JSON をフォールバック走査する。
    let mut inline_skip_until = 0usize;
    let mut attempts = 0usize;
    for (offset, ch) in trimmed.char_indices() {
        if offset < inline_skip_until || (ch != '{' && ch != '[') {
            continue;
        }
        attempts += 1;
        if attempts > 32 {
            break;
        }
        let mut de =
            serde_json::Deserializer::from_str(&trimmed[offset..]).into_iter::<serde_json::Value>();
        if let Some(Ok(val)) = de.next() {
            if let Some(windows) = parse_agy_usage_value(&val, now_ms) {
                return Some(windows);
            }
            inline_skip_until = offset.saturating_add(de.byte_offset().max(1));
        }
    }

    None
}

fn parse_agy_usage_value(val: &serde_json::Value, now_ms: u64) -> Option<Vec<UsageQuotaWindow>> {
    fn human_window_label(key: &str) -> String {
        match key.trim().to_ascii_lowercase().as_str() {
            "five_hour" | "5h" | "primary" => "セッション (5h)".to_owned(),
            "session" => "セッション".to_owned(),
            "weekly" | "seven_day" | "7d" | "secondary" => "週間 (7d)".to_owned(),
            "daily" | "24h" => "日次 (24h)".to_owned(),
            other if !other.is_empty() => key.trim().to_owned(),
            _ => "利用枠".to_owned(),
        }
    }

    fn normalize_group_window_suffix(raw: &str) -> Option<(&'static str, u8)> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "5h" | "five_hour" | "five-hour" | "five hour" | "five hour limit" | "5 hour"
            | "5 hour limit" | "primary" => Some(("5h", 0)),
            "daily" | "24h" | "one_day" | "1d" | "daily limit" => Some(("24h", 1)),
            "weekly" | "seven_day" | "seven-day" | "7d" | "weekly limit" | "7 day"
            | "7 day limit" | "secondary" => Some(("Weekly", 2)),
            _ => None,
        }
    }

    fn slugify_group_id(name: &str, group_idx: usize) -> String {
        let mut slug = String::new();
        let mut prev_dash = false;
        for ch in name.chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
                prev_dash = false;
            } else if !slug.is_empty() && !prev_dash {
                slug.push('-');
                prev_dash = true;
            }
        }
        let slug = slug.trim_matches('-');
        if slug.is_empty() {
            format!("group-{group_idx}")
        } else {
            slug.to_owned()
        }
    }

    fn extract_used_percent(obj: &serde_json::Map<String, serde_json::Value>) -> Option<f64> {
        obj.get("used_percent")
            .or_else(|| obj.get("usedPercent"))
            .or_else(|| obj.get("percent_used"))
            .and_then(serde_json::Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.clamp(0.0, 100.0))
            .or_else(|| {
                obj.get("utilization")
                    .or_else(|| obj.get("usage_ratio"))
                    .and_then(serde_json::Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(|v| {
                        let pct = if v <= 1.0 { v * 100.0 } else { v };
                        pct.clamp(0.0, 100.0)
                    })
            })
            .or_else(|| {
                obj.get("remaining_percent")
                    .or_else(|| obj.get("remainingPercent"))
                    .and_then(serde_json::Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(|v| (100.0 - v).clamp(0.0, 100.0))
            })
            .or_else(|| {
                obj.get("remaining_fraction")
                    .or_else(|| obj.get("remainingFraction"))
                    .and_then(serde_json::Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(|v| ((1.0 - v.clamp(0.0, 1.0)) * 100.0).clamp(0.0, 100.0))
            })
            .or_else(|| {
                let used = obj.get("used").and_then(serde_json::Value::as_f64)?;
                let limit = obj
                    .get("limit")
                    .or_else(|| obj.get("quota"))
                    .and_then(serde_json::Value::as_f64)?;
                if limit.is_finite() && limit > 0.0 && used.is_finite() && used >= 0.0 {
                    Some(used_percent_from_used_limit(used, limit))
                } else {
                    None
                }
            })
    }

    fn extract_resets_at_ms(
        obj: &serde_json::Map<String, serde_json::Value>,
        now_ms: u64,
    ) -> Option<u64> {
        obj.get("resets_at")
            .or_else(|| obj.get("resetsAt"))
            .or_else(|| obj.get("reset_at"))
            .or_else(|| obj.get("resetAt"))
            .or_else(|| obj.get("reset_time"))
            .or_else(|| obj.get("resetTime"))
            .and_then(parse_timestamp_value_ms)
            .filter(|&ts| ts > now_ms)
    }

    fn parse_one_window(
        fallback_key: &str,
        obj: &serde_json::Map<String, serde_json::Value>,
        now_ms: u64,
    ) -> Option<UsageQuotaWindow> {
        let used_percent = extract_used_percent(obj)?;

        let raw_id = obj
            .get("bucketId")
            .or_else(|| obj.get("bucket_id"))
            .or_else(|| obj.get("window_id"))
            .or_else(|| obj.get("id"))
            .or_else(|| obj.get("bucket"))
            .or_else(|| obj.get("model"))
            .or_else(|| obj.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_key);
        let window_id = if raw_id.is_empty() {
            "quota".to_owned()
        } else {
            raw_id.to_owned()
        };

        let window_label = obj
            .get("label")
            .or_else(|| obj.get("display_name"))
            .or_else(|| obj.get("displayName"))
            .or_else(|| obj.get("name"))
            .or_else(|| obj.get("model"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| human_window_label(&window_id));

        let resets_at_ms = extract_resets_at_ms(obj, now_ms);

        Some(UsageQuotaWindow {
            provider_id: "acp:agy".to_owned(),
            provider_display_name: "Antigravity".to_owned(),
            window_id,
            window_label,
            measure_kind: QuotaWindowMeasureKind::ExactLimit,
            remaining_percent: Some((100.0 - used_percent).clamp(0.0, 100.0)),
            used_percent: Some(used_percent),
            source_kind: Some(QuotaWindowSourceKind::OfficialTelemetry),
            used_value: used_percent.round() as u64,
            limit_value: Some(100),
            value_unit: "percent".to_owned(),
            resets_at_ms,
        })
    }

    fn push_unique(
        windows: &mut Vec<UsageQuotaWindow>,
        seen_window_ids: &mut HashSet<String>,
        win: UsageQuotaWindow,
    ) {
        if seen_window_ids.insert(win.window_id.clone()) {
            windows.push(win);
        }
    }

    fn parse_grouped_buckets(groups: &[serde_json::Value], now_ms: u64) -> Vec<UsageQuotaWindow> {
        let mut ranked: Vec<((u8, usize, usize), UsageQuotaWindow)> = Vec::new();
        for (group_idx, group_val) in groups.iter().enumerate() {
            let Some(group_obj) = group_val.as_object() else {
                continue;
            };
            let group_name = group_obj
                .get("displayName")
                .or_else(|| group_obj.get("display_name"))
                .or_else(|| group_obj.get("groupName"))
                .or_else(|| group_obj.get("group_name"))
                .or_else(|| group_obj.get("name"))
                .or_else(|| group_obj.get("label"))
                .or_else(|| group_obj.get("title"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let group_slug = slugify_group_id(group_name.unwrap_or(""), group_idx);

            let Some(buckets) = group_obj
                .get("buckets")
                .or_else(|| group_obj.get("windows"))
                .or_else(|| group_obj.get("quotas"))
                .and_then(serde_json::Value::as_array)
            else {
                continue;
            };

            for (bucket_idx, bucket_val) in buckets.iter().enumerate() {
                let Some(obj) = bucket_val.as_object() else {
                    continue;
                };
                let Some(used_percent) = extract_used_percent(obj) else {
                    continue;
                };

                let window_raw = obj
                    .get("window")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let display_raw = obj
                    .get("displayName")
                    .or_else(|| obj.get("display_name"))
                    .or_else(|| obj.get("label"))
                    .or_else(|| obj.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let (suffix, rank) = window_raw
                    .and_then(normalize_group_window_suffix)
                    .or_else(|| display_raw.and_then(normalize_group_window_suffix))
                    .map(|(s, r)| (s.to_owned(), r))
                    .unwrap_or_else(|| {
                        let fallback = display_raw.or(window_raw).unwrap_or("Quota");
                        (fallback.to_owned(), 3)
                    });

                let window_id = obj
                    .get("bucketId")
                    .or_else(|| obj.get("bucket_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| {
                        let part = obj
                            .get("window_id")
                            .or_else(|| obj.get("id"))
                            .or_else(|| obj.get("window"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_ascii_lowercase())
                            .unwrap_or_else(|| bucket_idx.to_string());
                        format!("{group_slug}:{part}")
                    });

                let window_label = match group_name {
                    Some(gname) => format!("{gname} · {suffix}"),
                    None => suffix,
                };

                let resets_at_ms = extract_resets_at_ms(obj, now_ms);
                ranked.push((
                    (rank, group_idx, bucket_idx),
                    UsageQuotaWindow {
                        provider_id: "acp:agy".to_owned(),
                        provider_display_name: "Antigravity".to_owned(),
                        window_id,
                        window_label,
                        measure_kind: QuotaWindowMeasureKind::ExactLimit,
                        remaining_percent: Some((100.0 - used_percent).clamp(0.0, 100.0)),
                        used_percent: Some(used_percent),
                        source_kind: Some(QuotaWindowSourceKind::OfficialTelemetry),
                        used_value: used_percent.round() as u64,
                        limit_value: Some(100),
                        value_unit: "percent".to_owned(),
                        resets_at_ms,
                    },
                ));
            }
        }

        // 5h 枠を週間枠より先に並べ、同一時間枠内は公式 JSON のグループ順を維持する。
        // 同一グループ内の重複 ID は排除し、異なるグループ間の ID 衝突のみ `:g{group_idx}` で識別する。
        ranked.sort_by_key(|(order, _)| *order);
        let mut windows = Vec::with_capacity(ranked.len());
        let mut seen_same_group: HashSet<(usize, String)> = HashSet::new();
        let mut seen_window_ids: HashSet<String> = HashSet::new();
        for ((_, group_idx, _), mut win) in ranked {
            if !seen_same_group.insert((group_idx, win.window_id.clone())) {
                continue;
            }
            if seen_window_ids.contains(&win.window_id) {
                win.window_id = format!("{}:g{group_idx}", win.window_id);
            }
            push_unique(&mut windows, &mut seen_window_ids, win);
        }
        windows
    }

    let mut windows = Vec::new();
    let mut seen_window_ids: HashSet<String> = HashSet::new();
    let collect_array = |arr: &[serde_json::Value],
                         windows: &mut Vec<UsageQuotaWindow>,
                         seen_window_ids: &mut HashSet<String>| {
        for (idx, item) in arr.iter().enumerate() {
            if let Some(obj) = item.as_object()
                && let Some(win) = parse_one_window(&format!("quota_{idx}"), obj, now_ms)
            {
                push_unique(windows, seen_window_ids, win);
            }
        }
    };

    if let Some(arr) = val.as_array() {
        collect_array(arr, &mut windows, &mut seen_window_ids);
    } else if let Some(root) = val.as_object() {
        let grouped_candidate = root
            .get("groups")
            .or_else(|| root.get("quotaSummary").and_then(|v| v.get("groups")))
            .or_else(|| root.get("quota_summary").and_then(|v| v.get("groups")))
            .or_else(|| root.get("data").and_then(|v| v.get("groups")))
            .or_else(|| {
                root.get("command")
                    .and_then(|v| v.get("data"))
                    .and_then(|v| v.get("groups"))
            })
            .or_else(|| root.get("command").and_then(|v| v.get("groups")))
            .or_else(|| {
                root.get("result")
                    .and_then(|v| v.get("data"))
                    .and_then(|v| v.get("groups"))
            })
            .or_else(|| root.get("result").and_then(|v| v.get("groups")))
            .and_then(serde_json::Value::as_array);
        if let Some(groups) = grouped_candidate {
            let grouped = parse_grouped_buckets(groups, now_ms);
            if !grouped.is_empty() {
                return Some(grouped);
            }
        }

        for list_key in ["windows", "quotas", "buckets", "models", "usage"] {
            if let Some(arr) = root.get(list_key).and_then(serde_json::Value::as_array) {
                collect_array(arr, &mut windows, &mut seen_window_ids);
                if !windows.is_empty() {
                    break;
                }
            }
        }
        if windows.is_empty() {
            let named_keys = [
                "five_hour",
                "session",
                "primary",
                "weekly",
                "seven_day",
                "secondary",
                "daily",
            ];
            for key in named_keys {
                if let Some(obj) = root.get(key).and_then(serde_json::Value::as_object)
                    && let Some(win) = parse_one_window(key, obj, now_ms)
                {
                    push_unique(&mut windows, &mut seen_window_ids, win);
                }
            }
            if windows.is_empty() {
                for container_key in ["usage", "quotas", "rate_limits"] {
                    if let Some(sub) = root
                        .get(container_key)
                        .and_then(serde_json::Value::as_object)
                    {
                        for key in named_keys {
                            if let Some(obj) = sub.get(key).and_then(serde_json::Value::as_object)
                                && let Some(win) = parse_one_window(key, obj, now_ms)
                            {
                                push_unique(&mut windows, &mut seen_window_ids, win);
                            }
                        }
                        if !windows.is_empty() {
                            break;
                        }
                    }
                }
            }
        }
    }

    if windows.is_empty() {
        None
    } else {
        Some(windows)
    }
}

/// 既定 `AGY_HOME` 失敗時のみ参照する `~/.gemini/antigravity` フォールバック先を解決する。
fn resolve_agy_fallback_home_dir() -> Option<PathBuf> {
    if std::env::var_os("AGY_HOME").is_some_and(|v| !v.to_string_lossy().trim().is_empty()) {
        return None;
    }
    let user_home = nexum_drivers::runtime_override::current_home_dir()?;
    let fallback = user_home.join(".gemini").join("antigravity");
    let default_agy = user_home.join(".agy");
    let is_real_dir = std::fs::symlink_metadata(&fallback)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
    if fallback == default_agy || !is_real_dir {
        return None;
    }
    Some(fallback)
}

enum AgyProbeOutcome {
    Ok(Vec<UsageQuotaWindow>),
    RetryableFailure,
    TimedOutOrSpawnFailed,
}

async fn refresh_agy_quota_windows(
    cache_key: AgyQuotaCacheKey,
    binary_override_norm: Option<String>,
    home_norm: Option<String>,
    now_ms: u64,
    force_refresh: bool,
) -> Option<Vec<UsageQuotaWindow>> {
    let _singleflight = agy_quota_fetch_lock().lock().await;

    if !force_refresh {
        let cached_hit_after_lock = agy_quota_cache().lock().ok().and_then(|guard| {
            guard
                .get(&cache_key)
                .filter(|entry| now_ms.saturating_sub(entry.fetched_at_ms) < entry.ttl_ms)
                .map(|entry| entry.windows.clone())
        });
        if let Some(windows) = cached_hit_after_lock {
            return windows;
        }
    }

    let resolved_bin = tokio::task::spawn_blocking(move || {
        let candidate = match binary_override_norm {
            Some(raw_bin) => expand_tilde_path(&raw_bin).to_string_lossy().into_owned(),
            None => "agy".to_owned(),
        };
        find_executable(&candidate).map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .ok()
    .flatten();

    let probed = match resolved_bin {
        Some(bin) => run_agy_usage_probe(&bin, home_norm.as_deref(), now_ms).await,
        None => None,
    };

    let ttl_ms = if probed.is_some() {
        AGY_QUOTA_CACHE_TTL_OK_MS
    } else {
        AGY_QUOTA_CACHE_TTL_ERR_MS
    };
    if let Ok(mut guard) = agy_quota_cache().lock() {
        if guard.len() >= AGY_QUOTA_CACHE_MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(
            cache_key,
            AgyQuotaCacheEntry {
                fetched_at_ms: now_ms,
                ttl_ms,
                windows: probed.clone(),
            },
        );
    }
    probed
}

async fn probe_agy_quota_windows_cached(
    binary_override: Option<&str>,
    home_dir_override: Option<&str>,
    now_ms: u64,
    force_refresh: bool,
) -> Option<Vec<UsageQuotaWindow>> {
    let binary_override_norm = binary_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let home_norm = home_dir_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let cache_key = AgyQuotaCacheKey {
        binary_override: binary_override_norm.clone(),
        home_dir: home_norm.clone(),
    };

    if !force_refresh {
        // ロック取得前の高速 SWR パス（MutexGuard は .await 前に解放）。
        let lookup = agy_quota_cache()
            .lock()
            .ok()
            .map(|guard| {
                let Some(entry) = guard.get(&cache_key) else {
                    return CacheLookup::Miss;
                };
                let age_ms = now_ms.saturating_sub(entry.fetched_at_ms);
                if age_ms < entry.ttl_ms {
                    CacheLookup::Fresh(entry.windows.clone())
                } else if age_ms < QUOTA_PROBE_STALE_TTL_MS && entry.windows.is_some() {
                    CacheLookup::Stale(entry.windows.clone())
                } else {
                    CacheLookup::Miss
                }
            })
            .unwrap_or(CacheLookup::Miss);

        match lookup {
            CacheLookup::Fresh(windows) => return windows,
            CacheLookup::Stale(windows) => {
                if let Some(guard) = agy_quota_in_flight().try_acquire(cache_key.clone()) {
                    tokio::spawn(async move {
                        let _guard = guard;
                        let _ = refresh_agy_quota_windows(
                            cache_key,
                            binary_override_norm,
                            home_norm,
                            now_ms,
                            false,
                        )
                        .await;
                    });
                }
                return windows;
            }
            CacheLookup::Miss => {
                let handle = tokio::spawn(async move {
                    refresh_agy_quota_windows(
                        cache_key,
                        binary_override_norm,
                        home_norm,
                        now_ms,
                        false,
                    )
                    .await
                });
                return match tokio::time::timeout(
                    Duration::from_millis(COLD_USAGE_PROBE_WAIT_MS),
                    handle,
                )
                .await
                {
                    Ok(Ok(windows)) => windows,
                    _ => None,
                };
            }
        }
    }

    refresh_agy_quota_windows(cache_key, binary_override_norm, home_norm, now_ms, true).await
}

async fn run_agy_usage_probe(
    binary: &str,
    home_dir_override: Option<&str>,
    now_ms: u64,
) -> Option<Vec<UsageQuotaWindow>> {
    let deadline = Instant::now() + AGY_PROBE_TIMEOUT;
    match run_agy_usage_probe_once(binary, home_dir_override, now_ms, AGY_PROBE_TIMEOUT).await {
        AgyProbeOutcome::Ok(windows) => return Some(windows),
        AgyProbeOutcome::TimedOutOrSpawnFailed => return None,
        AgyProbeOutcome::RetryableFailure => {}
    }

    if home_dir_override.is_none()
        && deadline.saturating_duration_since(Instant::now()) >= AGY_PROBE_MIN_FALLBACK_BUDGET
        && let Some(fallback_dir) = tokio::task::spawn_blocking(resolve_agy_fallback_home_dir)
            .await
            .ok()
            .flatten()
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < AGY_PROBE_MIN_FALLBACK_BUDGET {
            return None;
        }
        let fallback_str = fallback_dir.to_string_lossy();
        if let AgyProbeOutcome::Ok(windows) =
            run_agy_usage_probe_once(binary, Some(fallback_str.as_ref()), now_ms, remaining).await
        {
            return Some(windows);
        }
    }
    None
}

async fn run_agy_usage_probe_once(
    binary: &str,
    home_dir_override: Option<&str>,
    now_ms: u64,
    timeout: Duration,
) -> AgyProbeOutcome {
    let mut cmd = Command::new(binary);
    cmd.args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    sanitize_plan_cli_env(&mut cmd);
    if apply_home_dir_env(&mut cmd, Some("AGY_HOME"), home_dir_override).is_err() {
        return AgyProbeOutcome::TimedOutOrSpawnFailed;
    }

    let Ok(mut child) = cmd.spawn() else {
        return AgyProbeOutcome::TimedOutOrSpawnFailed;
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let mut out_task = tokio::spawn(async move {
        match stdout {
            Some(s) => drain_pipe_bounded(s, AGY_MAX_OUTPUT_BYTES).await,
            None => Vec::new(),
        }
    });
    let mut err_task = tokio::spawn(async move {
        match stderr {
            Some(s) => drain_pipe_bounded(s, AGY_MAX_OUTPUT_BYTES).await,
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
            return AgyProbeOutcome::TimedOutOrSpawnFailed;
        }
    };

    let stdout_bytes = match tokio::time::timeout(AGY_PIPE_DRAIN_TIMEOUT, &mut out_task).await {
        Ok(Ok(bytes)) => bytes,
        _ => {
            out_task.abort();
            Vec::new()
        }
    };
    let _ = tokio::time::timeout(AGY_PIPE_DRAIN_TIMEOUT, &mut err_task).await;
    err_task.abort();

    if !status.success() {
        return AgyProbeOutcome::RetryableFailure;
    }
    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    match parse_agy_usage_json(&stdout_text, now_ms) {
        Some(windows) => AgyProbeOutcome::Ok(windows),
        None => AgyProbeOutcome::RetryableFailure,
    }
}

fn merge_external_events_into_rolling(
    rolling: &mut Vec<RollingDriverUsageRow>,
    events: &[&ExternalUsageEvent],
    window_start_ms: u64,
    window_end_ms: u64,
) {
    let mut index_by_driver: HashMap<String, usize> = rolling
        .iter()
        .enumerate()
        .map(|(i, r)| (r.driver_id.clone(), i))
        .collect();
    let mut seen_sessions: HashMap<String, HashSet<String>> = HashMap::new();

    for ev in events {
        if ev.timestamp_ms < window_start_ms || ev.timestamp_ms > window_end_ms {
            continue;
        }
        let idx = if let Some(&i) = index_by_driver.get(&ev.driver_id) {
            i
        } else {
            let i = rolling.len();
            rolling.push(RollingDriverUsageRow {
                driver_id: ev.driver_id.clone(),
                session_count: 0,
                event_count: 0,
                turn_count: 0,
                input_tokens: 0,
                output_tokens: 0,
                cached_input_tokens: 0,
                cache_creation_input_tokens: 0,
                reported_cost_microdollars: 0,
                oldest_event_at_ms: None,
            });
            index_by_driver.insert(ev.driver_id.clone(), i);
            i
        };
        let row = &mut rolling[idx];
        if seen_sessions
            .entry(ev.driver_id.clone())
            .or_default()
            .insert(ev.session_id.clone())
        {
            row.session_count = row.session_count.saturating_add(1);
        }
        row.event_count = row.event_count.saturating_add(1);
        row.turn_count = row.turn_count.saturating_add(1);
        row.input_tokens = row.input_tokens.saturating_add(ev.input_tokens);
        row.output_tokens = row.output_tokens.saturating_add(ev.output_tokens);
        row.cached_input_tokens = row
            .cached_input_tokens
            .saturating_add(ev.cached_input_tokens);
        row.cache_creation_input_tokens = row
            .cache_creation_input_tokens
            .saturating_add(ev.cache_creation_input_tokens);
        row.oldest_event_at_ms = Some(
            row.oldest_event_at_ms
                .map(|cur| cur.min(ev.timestamp_ms))
                .unwrap_or(ev.timestamp_ms),
        );
    }
}

fn add_external_event_to_bucket(
    bucket: &mut UsageMetricsBucket,
    ev: &ExternalUsageEvent,
    pricing: Option<ModelPricingRates>,
) {
    let exclusive_cache = is_exclusive_cache_input(&ev.driver_id, Some(&ev.model_id));
    let (uncached_input, processed) = compute_processed_tokens(
        ev.input_tokens,
        ev.cached_input_tokens,
        ev.cache_creation_input_tokens,
        ev.output_tokens,
        exclusive_cache,
    );
    bucket.turn_count = bucket.turn_count.saturating_add(1);
    bucket.input_tokens = bucket.input_tokens.saturating_add(ev.input_tokens);
    bucket.output_tokens = bucket.output_tokens.saturating_add(ev.output_tokens);
    bucket.cached_input_tokens = bucket
        .cached_input_tokens
        .saturating_add(ev.cached_input_tokens);
    bucket.cache_creation_input_tokens = bucket
        .cache_creation_input_tokens
        .saturating_add(ev.cache_creation_input_tokens);
    if let Some(rates) = pricing {
        let micro = tokens_rate_to_microdollars(uncached_input, rates.input_per_million_usd)
            .saturating_add(tokens_rate_to_microdollars(
                ev.cached_input_tokens,
                rates.cache_read_per_million_usd,
            ))
            .saturating_add(tokens_rate_to_microdollars(
                ev.cache_creation_input_tokens,
                rates.cache_write_per_million_usd,
            ))
            .saturating_add(tokens_rate_to_microdollars(
                ev.output_tokens,
                rates.output_per_million_usd,
            ));
        bucket.estimated_cost_usd += (micro as f64) / 1_000_000.0;
    } else {
        bucket.unpriced_tokens = bucket.unpriced_tokens.saturating_add(processed);
    }
}

fn merge_external_events_into_global(
    global: &mut UsagePeriodSummary,
    events: &[&ExternalUsageEvent],
    today_start_ms: u64,
    month_start_ms: u64,
    providers: &[ProviderPresetDescriptor],
) {
    for ev in events {
        let pricing = resolve_model_pricing(providers, None, &ev.model_id);
        add_external_event_to_bucket(&mut global.all_time, ev, pricing);
        if ev.timestamp_ms >= month_start_ms {
            add_external_event_to_bucket(&mut global.this_month, ev, pricing);
        }
        if ev.timestamp_ms >= today_start_ms {
            add_external_event_to_bucket(&mut global.today, ev, pricing);
        }
    }
}

fn merge_external_events_into_window_query(
    query: &mut UsageWindowQueryResult,
    events: &[&ExternalUsageEvent],
    spec: PeriodWindowSpec,
    tz_offset_minutes: i32,
) {
    let mut row_map: HashMap<(i64, String, String), UsageWindowBucketRow> = HashMap::new();
    let mut seen_sessions: HashSet<(String, String, String)> = HashSet::new();

    for ev in events {
        if ev.timestamp_ms < spec.query_start_ms || ev.timestamp_ms > spec.query_end_ms {
            continue;
        }
        let bucket_index =
            utc_to_local_bucket_index(ev.timestamp_ms, tz_offset_minutes, spec.granularity);
        let bucket_start_ms =
            local_bucket_start_utc_ms(bucket_index, tz_offset_minutes, spec.granularity);

        if seen_sessions.insert((
            ev.driver_id.clone(),
            ev.session_id.clone(),
            ev.model_id.clone(),
        )) {
            query.sessions.push(UsageWindowSessionRef {
                session_id: format!("ext:{}:{}", ev.driver_id, ev.session_id),
                workspace_id: String::new(),
                driver_id: ev.driver_id.clone(),
                model_override: Some(ev.model_id.clone()),
                harness_name: None,
                harness_role: None,
            });
        }

        let key = (bucket_index, ev.driver_id.clone(), ev.model_id.clone());
        let row = row_map.entry(key).or_insert_with(|| UsageWindowBucketRow {
            bucket_index,
            bucket_start_ms,
            workspace_id: String::new(),
            driver_id: ev.driver_id.clone(),
            model_override: Some(ev.model_id.clone()),
            harness_name: None,
            harness_role: None,
            event_count: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            reported_cost_microdollars: 0,
            reported_cost_event_count: 0,
            unreported_input_tokens: 0,
            unreported_output_tokens: 0,
            unreported_cached_input_tokens: 0,
            unreported_cache_creation_input_tokens: 0,
        });
        row.event_count = row.event_count.saturating_add(1);
        row.input_tokens = row.input_tokens.saturating_add(ev.input_tokens);
        row.output_tokens = row.output_tokens.saturating_add(ev.output_tokens);
        row.cached_input_tokens = row
            .cached_input_tokens
            .saturating_add(ev.cached_input_tokens);
        row.cache_creation_input_tokens = row
            .cache_creation_input_tokens
            .saturating_add(ev.cache_creation_input_tokens);
        row.unreported_input_tokens = row.unreported_input_tokens.saturating_add(ev.input_tokens);
        row.unreported_output_tokens = row
            .unreported_output_tokens
            .saturating_add(ev.output_tokens);
        row.unreported_cached_input_tokens = row
            .unreported_cached_input_tokens
            .saturating_add(ev.cached_input_tokens);
        row.unreported_cache_creation_input_tokens = row
            .unreported_cache_creation_input_tokens
            .saturating_add(ev.cache_creation_input_tokens);

        query.turn_count = query.turn_count.saturating_add(1);
    }

    query.rows.extend(row_map.into_values());
}

const CODEX_TAIL_MAX_BYTES: u64 = 256 * 1024;
const CODEX_MAX_SCAN_DEPTH: usize = 4;
const CODEX_MAX_CANDIDATE_FILES: usize = 8;

/// 定額 CLI プロバイダーの公式テレメトリ（OAuth API / ローカルログ）から抽出した単一クォータ枠。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PlanQuotaWindow {
    pub(crate) used_percent: f64,
    #[allow(dead_code)]
    pub(crate) window_minutes: Option<u64>,
    pub(crate) resets_at_ms: Option<u64>,
}

/// 定額 CLI プロバイダーの primary (5h) / secondary (7d) クォータ情報。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct PlanQuotaTelemetry {
    pub(crate) primary: Option<PlanQuotaWindow>,
    pub(crate) secondary: Option<PlanQuotaWindow>,
}

#[allow(dead_code)]
pub(crate) type CodexRateLimitWindow = PlanQuotaWindow;
pub(crate) type CodexLocalTelemetry = PlanQuotaTelemetry;

fn merge_plan_quota_telemetry(
    preferred: Option<PlanQuotaTelemetry>,
    fallback: Option<PlanQuotaTelemetry>,
) -> Option<PlanQuotaTelemetry> {
    let primary = preferred
        .and_then(|t| t.primary)
        .or_else(|| fallback.and_then(|t| t.primary));
    let secondary = preferred
        .and_then(|t| t.secondary)
        .or_else(|| fallback.and_then(|t| t.secondary));
    if primary.is_some() || secondary.is_some() {
        Some(PlanQuotaTelemetry { primary, secondary })
    } else {
        None
    }
}

fn used_percent_from_used_limit(used: f64, limit: f64) -> f64 {
    if !limit.is_finite() || limit <= 0.0 {
        return 0.0;
    }
    let safe_used = if used.is_finite() && used > 0.0 {
        used
    } else {
        0.0
    };
    ((safe_used / limit) * 100.0).clamp(0.0, 100.0)
}

fn is_codex_driver_id(driver_id: &str) -> bool {
    let lower = driver_id.trim().to_ascii_lowercase();
    lower == "codex" || lower == "acp:codex" || lower.contains("codex")
}

fn is_claude_driver_id(driver_id: &str) -> bool {
    let lower = driver_id.trim().to_ascii_lowercase();
    if lower == BUILTIN_HARNESS_DRIVER_ID {
        return false;
    }
    lower == "claude-cli" || lower == "claude" || lower.contains("claude")
}

fn remote_quota_probe_allowed() -> bool {
    if cfg!(test) {
        return false;
    }
    !matches!(
        std::env::var("NEXUM_DISABLE_REMOTE_USAGE_PROBE")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

fn resolve_claude_home_dir(home_dir_override: Option<&str>) -> Option<PathBuf> {
    if let Some(raw_home) = home_dir_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(expand_tilde_path(raw_home));
    }
    if let Ok(cfg_dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = cfg_dir.trim();
        if !trimmed.is_empty() {
            return Some(expand_tilde_path(trimmed));
        }
    }
    nexum_drivers::runtime_override::current_home_dir().map(|h| h.join(".claude"))
}

fn resolve_codex_home_dir(home_dir_override: Option<&str>) -> Option<PathBuf> {
    if let Some(raw_home) = home_dir_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(expand_tilde_path(raw_home));
    }
    if let Ok(codex_home) = std::env::var("CODEX_HOME") {
        let trimmed = codex_home.trim();
        if !trimmed.is_empty() {
            return Some(expand_tilde_path(trimmed));
        }
    }
    nexum_drivers::runtime_override::current_home_dir().map(|h| h.join(".codex"))
}

/// シンボリックリンク・非通常ファイル・上限超過を拒否しつつ小ファイルを読み取る。
fn read_small_file_readonly(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let sym_meta = std::fs::symlink_metadata(path).ok()?;
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return None;
    }
    if sym_meta.len() == 0 || sym_meta.len() > max_bytes as u64 {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(sym_meta.len() as usize);
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    if buf.is_empty() || buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

/// 認証トークンは `Debug` 実装を持たず、ログ・キャッシュキーへ平文出力されない。
struct ClaudeOAuthCredential {
    access_token: String,
}

struct CodexOAuthCredential {
    access_token: String,
    account_id: Option<String>,
}

fn is_valid_header_value(s: &str) -> bool {
    !s.is_empty()
        && !s.bytes().any(|b| b < 0x20 || b == 0x7f)
        && reqwest::header::HeaderValue::from_str(s).is_ok()
}

fn parse_claude_credentials_json(bytes: &[u8], now_ms: u64) -> Option<ClaudeOAuthCredential> {
    let root: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let oauth = root.get("claudeAiOauth")?.as_object()?;
    if let Some(expires_ms) = parse_json_timestamp_ms(oauth.get("expiresAt"))
        && expires_ms <= now_ms
    {
        return None;
    }
    let token = oauth
        .get("accessToken")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| is_valid_header_value(s))?;
    Some(ClaudeOAuthCredential {
        access_token: token.to_owned(),
    })
}

fn read_claude_oauth_credential(
    home_dir_override: Option<&str>,
    now_ms: u64,
) -> Option<ClaudeOAuthCredential> {
    let home = resolve_claude_home_dir(home_dir_override);
    if let Some(ref dir) = home {
        let cred_path = dir.join(".credentials.json");
        if let Some(bytes) = read_small_file_readonly(&cred_path, OAUTH_CREDENTIAL_MAX_BYTES) {
            return parse_claude_credentials_json(&bytes, now_ms);
        }
    }

    #[cfg(target_os = "macos")]
    {
        let has_override = home_dir_override
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let has_env = std::env::var_os("CLAUDE_CONFIG_DIR")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        if !has_override
            && !has_env
            && let Some(bytes) = read_claude_macos_keychain_bounded()
        {
            return parse_claude_credentials_json(&bytes, now_ms);
        }
    }

    None
}

#[cfg(target_os = "macos")]
fn read_claude_macos_keychain_bounded() -> Option<Vec<u8>> {
    use std::process::Command as StdCommand;
    use std::time::Instant;

    let mut child = StdCommand::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            "Claude Code-credentials",
            "-w",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout
            .by_ref()
            .take(OAUTH_CREDENTIAL_MAX_BYTES as u64 + 1)
            .read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + MACOS_KEYCHAIN_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    }?;

    let bytes = reader.join().ok()?;
    if !status.success() || bytes.is_empty() || bytes.len() > OAUTH_CREDENTIAL_MAX_BYTES {
        return None;
    }
    Some(bytes)
}

fn parse_codex_auth_json(bytes: &[u8]) -> Option<CodexOAuthCredential> {
    let root: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let tokens = root.get("tokens")?.as_object()?;
    let access_token = tokens
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| is_valid_header_value(s))?;
    let account_id = tokens
        .get("account_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| is_valid_header_value(s))
        .map(ToOwned::to_owned);
    Some(CodexOAuthCredential {
        access_token: access_token.to_owned(),
        account_id,
    })
}

fn read_codex_oauth_credential(home_dir_override: Option<&str>) -> Option<CodexOAuthCredential> {
    let home = resolve_codex_home_dir(home_dir_override)?;
    let auth_path = home.join("auth.json");
    let bytes = read_small_file_readonly(&auth_path, OAUTH_CREDENTIAL_MAX_BYTES)?;
    parse_codex_auth_json(&bytes)
}

fn hash_token_for_cache(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct OAuthQuotaCacheKey {
    provider: &'static str,
    home_override: String,
    token_sha256: String,
}

#[derive(Debug, Clone, Copy)]
struct OAuthQuotaCacheEntry {
    inserted_at_ms: u64,
    expires_at_ms: u64,
    telemetry: Option<PlanQuotaTelemetry>,
    rate_limited: bool,
}

#[derive(Debug)]
struct OAuthQuotaCache {
    max_entries: usize,
    entries: HashMap<OAuthQuotaCacheKey, OAuthQuotaCacheEntry>,
}

impl OAuthQuotaCache {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            entries: HashMap::new(),
        }
    }

    fn get(&self, key: &OAuthQuotaCacheKey, now_ms: u64) -> Option<Option<PlanQuotaTelemetry>> {
        let entry = self.entries.get(key)?;
        if now_ms < entry.expires_at_ms {
            Some(entry.telemetry)
        } else {
            None
        }
    }

    /// `force_refresh == false` のときは TTL 内の全エントリを返し、
    /// `force_refresh == true` のときでも 429 `Retry-After` バックオフ中はキャッシュ（`None`）を返す。
    fn get_for_refresh(
        &self,
        key: &OAuthQuotaCacheKey,
        now_ms: u64,
        force_refresh: bool,
    ) -> Option<Option<PlanQuotaTelemetry>> {
        let entry = self.entries.get(key)?;
        if now_ms < entry.expires_at_ms && (!force_refresh || entry.rate_limited) {
            Some(entry.telemetry)
        } else {
            None
        }
    }

    /// `(provider, home_override)` に対応する最新エントリを SWR 判定で参照する。
    /// 期限切れの負キャッシュ（`None`）は `Stale` として返さず `Miss` 扱いにして再プローブする。
    fn lookup_latest_for_home(
        &self,
        provider: &'static str,
        home_override: &str,
        now_ms: u64,
        stale_window_ms: u64,
    ) -> CacheLookup<Option<PlanQuotaTelemetry>> {
        let Some(entry) = self
            .entries
            .iter()
            .filter(|(k, _)| k.provider == provider && k.home_override == home_override)
            .max_by_key(|(_, entry)| entry.inserted_at_ms)
            .map(|(_, entry)| entry)
        else {
            return CacheLookup::Miss;
        };
        if now_ms < entry.expires_at_ms {
            CacheLookup::Fresh(entry.telemetry)
        } else if now_ms.saturating_sub(entry.inserted_at_ms) < stale_window_ms
            && entry.telemetry.is_some()
        {
            CacheLookup::Stale(entry.telemetry)
        } else {
            CacheLookup::Miss
        }
    }

    fn insert(
        &mut self,
        key: OAuthQuotaCacheKey,
        telemetry: Option<PlanQuotaTelemetry>,
        now_ms: u64,
        ttl_ms: u64,
    ) {
        self.insert_with_rate_limit(key, telemetry, now_ms, ttl_ms, false);
    }

    fn insert_with_rate_limit(
        &mut self,
        key: OAuthQuotaCacheKey,
        telemetry: Option<PlanQuotaTelemetry>,
        now_ms: u64,
        ttl_ms: u64,
        rate_limited: bool,
    ) {
        if !self.entries.contains_key(&key)
            && self.entries.len() >= self.max_entries
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.inserted_at_ms)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(
            key,
            OAuthQuotaCacheEntry {
                inserted_at_ms: now_ms,
                expires_at_ms: now_ms.saturating_add(ttl_ms),
                telemetry,
                rate_limited,
            },
        );
    }
}

fn oauth_quota_cache() -> &'static Mutex<OAuthQuotaCache> {
    static CACHE: OnceLock<Mutex<OAuthQuotaCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(OAuthQuotaCache::new(OAUTH_QUOTA_CACHE_MAX_ENTRIES)))
}

fn claude_oauth_fetch_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn codex_oauth_fetch_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

const MISSING_CREDENTIAL_CACHE_SENTINEL: &str = "<missing>";

fn parse_retry_after_ms(header_val: Option<&str>) -> u64 {
    let Some(raw) = header_val.map(str::trim).filter(|s| !s.is_empty()) else {
        return OAUTH_QUOTA_CACHE_TTL_429_DEFAULT_MS;
    };
    match raw.parse::<u64>() {
        Ok(secs) => secs
            .clamp(
                OAUTH_QUOTA_CACHE_429_MIN_SECS,
                OAUTH_QUOTA_CACHE_429_MAX_SECS,
            )
            .saturating_mul(1_000),
        Err(_) => OAUTH_QUOTA_CACHE_TTL_429_DEFAULT_MS,
    }
}

fn oauth_http_client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(OAUTH_CONNECT_TIMEOUT)
                .timeout(OAUTH_REQUEST_TIMEOUT)
                .build()
                .ok()
        })
        .as_ref()
}

async fn read_response_body_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Option<String> {
    if response
        .content_length()
        .is_some_and(|n| n > max_bytes as u64)
    {
        return None;
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).ok()
}

enum OAuthFetchOutcome {
    Ok(PlanQuotaTelemetry),
    RateLimited { retry_after_ms: u64 },
    Failed,
}

fn parse_non_negative_percent(val: Option<&serde_json::Value>) -> Option<f64> {
    let n = val?.as_f64()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Some(n.clamp(0.0, 100.0))
}

fn parse_json_timestamp_ms(val: Option<&serde_json::Value>) -> Option<u64> {
    let raw = val?;
    if raw.is_null() {
        return None;
    }
    if let Some(s) = raw.as_str() {
        parse_rfc3339_to_epoch_ms(s)
    } else {
        normalize_epoch_to_ms(raw)
    }
}

/// Anthropic OAuth `/api/oauth/usage` 応答 JSON を `PlanQuotaTelemetry` へ正規化する。
fn parse_claude_oauth_usage_json(body: &str, now_ms: u64) -> Option<PlanQuotaTelemetry> {
    let root: serde_json::Value = serde_json::from_str(body).ok()?;
    let obj = root.as_object()?;

    let parse_named_window = |key: &str, window_minutes: u64| -> Option<PlanQuotaWindow> {
        let win = obj.get(key)?.as_object()?;
        let used_percent = parse_non_negative_percent(win.get("utilization_precise"))
            .or_else(|| parse_non_negative_percent(win.get("utilization")))?;
        let resets_at_ms = parse_json_timestamp_ms(win.get("resets_at")).filter(|&ts| ts > now_ms);
        Some(PlanQuotaWindow {
            used_percent,
            window_minutes: Some(window_minutes),
            resets_at_ms,
        })
    };

    let mut primary = parse_named_window("five_hour", 300);
    let mut secondary = parse_named_window("seven_day", 10_080);

    if (primary.is_none() || secondary.is_none())
        && let Some(limits) = obj.get("limits").and_then(serde_json::Value::as_array)
    {
        for item in limits {
            let Some(entry) = item.as_object() else {
                continue;
            };
            let Some(kind) = entry.get("kind").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(used_percent) = parse_non_negative_percent(entry.get("percent_precise"))
                .or_else(|| parse_non_negative_percent(entry.get("percent")))
            else {
                continue;
            };
            let resets_at_ms =
                parse_json_timestamp_ms(entry.get("resets_at")).filter(|&ts| ts > now_ms);
            match kind {
                "session" if primary.is_none() => {
                    primary = Some(PlanQuotaWindow {
                        used_percent,
                        window_minutes: Some(300),
                        resets_at_ms,
                    });
                }
                "weekly_all" if secondary.is_none() => {
                    secondary = Some(PlanQuotaWindow {
                        used_percent,
                        window_minutes: Some(10_080),
                        resets_at_ms,
                    });
                }
                _ => {}
            }
        }
    }

    if primary.is_some() || secondary.is_some() {
        Some(PlanQuotaTelemetry { primary, secondary })
    } else {
        None
    }
}

/// Codex OAuth `wham/usage` 応答 JSON を `PlanQuotaTelemetry` へ正規化する。
fn parse_codex_wham_usage_json(body: &str, now_ms: u64) -> Option<PlanQuotaTelemetry> {
    let root: serde_json::Value = serde_json::from_str(body).ok()?;
    let rate_limit = root.get("rate_limit")?.as_object()?;

    let parse_wham_window = |key: &str| -> Option<PlanQuotaWindow> {
        let win = rate_limit.get(key)?.as_object()?;
        let used_percent = parse_non_negative_percent(win.get("used_percent"))?;
        let window_minutes = win
            .get("limit_window_seconds")
            .and_then(serde_json::Value::as_u64)
            .map(|secs| secs / 60)
            .filter(|&mins| mins > 0);
        let resets_at_ms = parse_json_timestamp_ms(win.get("reset_at"))
            .filter(|&ts| ts > now_ms)
            .or_else(|| {
                win.get("reset_after_seconds")
                    .and_then(serde_json::Value::as_u64)
                    .filter(|&secs| secs > 0)
                    .map(|secs| now_ms.saturating_add(secs.saturating_mul(1_000)))
            });
        Some(PlanQuotaWindow {
            used_percent,
            window_minutes,
            resets_at_ms,
        })
    };

    let primary = parse_wham_window("primary_window");
    let secondary = parse_wham_window("secondary_window");
    if primary.is_some() || secondary.is_some() {
        Some(PlanQuotaTelemetry { primary, secondary })
    } else {
        None
    }
}

async fn fetch_claude_oauth_quota_from_url(
    url: &str,
    access_token: &str,
    now_ms: u64,
) -> OAuthFetchOutcome {
    let Some(client) = oauth_http_client() else {
        return OAuthFetchOutcome::Failed;
    };
    let response = match client
        .get(url)
        .bearer_auth(access_token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "claude-code/2.1.0")
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(_) => return OAuthFetchOutcome::Failed,
    };

    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after_ms = parse_retry_after_ms(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
        );
        return OAuthFetchOutcome::RateLimited { retry_after_ms };
    }
    if !response.status().is_success() {
        return OAuthFetchOutcome::Failed;
    }
    let Some(body) = read_response_body_bounded(response, OAUTH_RESPONSE_MAX_BYTES).await else {
        return OAuthFetchOutcome::Failed;
    };
    match parse_claude_oauth_usage_json(&body, now_ms) {
        Some(telemetry) => OAuthFetchOutcome::Ok(telemetry),
        None => OAuthFetchOutcome::Failed,
    }
}

async fn fetch_codex_wham_quota_from_url(
    url: &str,
    cred: &CodexOAuthCredential,
    now_ms: u64,
) -> OAuthFetchOutcome {
    let Some(client) = oauth_http_client() else {
        return OAuthFetchOutcome::Failed;
    };
    let mut req = client
        .get(url)
        .bearer_auth(&cred.access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "codex-cli");
    if let Some(account_id) = cred.account_id.as_deref() {
        req = req.header("ChatGPT-Account-Id", account_id);
    }
    let response = match req.send().await {
        Ok(resp) => resp,
        Err(_) => return OAuthFetchOutcome::Failed,
    };

    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after_ms = parse_retry_after_ms(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
        );
        return OAuthFetchOutcome::RateLimited { retry_after_ms };
    }
    if !response.status().is_success() {
        return OAuthFetchOutcome::Failed;
    }
    let Some(body) = read_response_body_bounded(response, OAUTH_RESPONSE_MAX_BYTES).await else {
        return OAuthFetchOutcome::Failed;
    };
    match parse_codex_wham_usage_json(&body, now_ms) {
        Some(telemetry) => OAuthFetchOutcome::Ok(telemetry),
        None => OAuthFetchOutcome::Failed,
    }
}

async fn refresh_claude_oauth_quota(
    home_norm: Option<String>,
    now_ms: u64,
    force_refresh: bool,
) -> Option<PlanQuotaTelemetry> {
    let _singleflight = claude_oauth_fetch_lock().lock().await;

    let home_key = home_norm.clone().unwrap_or_default();
    let missing_key = OAuthQuotaCacheKey {
        provider: "claude",
        home_override: home_key.clone(),
        token_sha256: MISSING_CREDENTIAL_CACHE_SENTINEL.to_owned(),
    };
    if !force_refresh
        && let Ok(guard) = oauth_quota_cache().lock()
        && let Some(cached) = guard.get(&missing_key, now_ms)
    {
        return cached;
    }

    let home_for_blocking = home_norm.clone();
    let Some(cred) = tokio::task::spawn_blocking(move || {
        read_claude_oauth_credential(home_for_blocking.as_deref(), now_ms)
    })
    .await
    .ok()
    .flatten() else {
        if let Ok(mut guard) = oauth_quota_cache().lock() {
            guard.insert(missing_key, None, now_ms, OAUTH_QUOTA_CACHE_TTL_ERR_MS);
        }
        return None;
    };

    let cache_key = OAuthQuotaCacheKey {
        provider: "claude",
        home_override: home_key,
        token_sha256: hash_token_for_cache(&cred.access_token),
    };
    if let Ok(guard) = oauth_quota_cache().lock()
        && let Some(cached) = guard.get_for_refresh(&cache_key, now_ms, force_refresh)
    {
        return cached;
    }

    let outcome =
        fetch_claude_oauth_quota_from_url(CLAUDE_OAUTH_USAGE_URL, &cred.access_token, now_ms).await;
    let (result, ttl_ms, rate_limited) = match outcome {
        OAuthFetchOutcome::Ok(telemetry) => (Some(telemetry), OAUTH_QUOTA_CACHE_TTL_OK_MS, false),
        OAuthFetchOutcome::RateLimited { retry_after_ms } => (None, retry_after_ms, true),
        OAuthFetchOutcome::Failed => (None, OAUTH_QUOTA_CACHE_TTL_ERR_MS, false),
    };
    if let Ok(mut guard) = oauth_quota_cache().lock() {
        guard.insert_with_rate_limit(cache_key, result, now_ms, ttl_ms, rate_limited);
    }
    result
}

async fn fetch_claude_oauth_quota_cached(
    home_dir_override: Option<&str>,
    now_ms: u64,
    force_refresh: bool,
) -> Option<PlanQuotaTelemetry> {
    let home_norm = home_dir_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let home_key = home_norm.clone().unwrap_or_default();

    if !force_refresh {
        let lookup = oauth_quota_cache()
            .lock()
            .ok()
            .map(|guard| {
                guard.lookup_latest_for_home("claude", &home_key, now_ms, QUOTA_PROBE_STALE_TTL_MS)
            })
            .unwrap_or(CacheLookup::Miss);

        match lookup {
            CacheLookup::Fresh(cached) => return cached,
            CacheLookup::Stale(cached) => {
                if let Some(guard) = oauth_quota_in_flight().try_acquire(("claude", home_key)) {
                    tokio::spawn(async move {
                        let _guard = guard;
                        let _ = refresh_claude_oauth_quota(home_norm, now_ms, false).await;
                    });
                }
                return cached;
            }
            CacheLookup::Miss => {
                let handle = tokio::spawn(async move {
                    refresh_claude_oauth_quota(home_norm, now_ms, false).await
                });
                return match tokio::time::timeout(
                    Duration::from_millis(COLD_USAGE_PROBE_WAIT_MS),
                    handle,
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    _ => None,
                };
            }
        }
    }

    refresh_claude_oauth_quota(home_norm, now_ms, true).await
}

async fn refresh_codex_wham_quota(
    home_norm: Option<String>,
    now_ms: u64,
    force_refresh: bool,
) -> Option<PlanQuotaTelemetry> {
    let _singleflight = codex_oauth_fetch_lock().lock().await;

    let home_key = home_norm.clone().unwrap_or_default();
    let missing_key = OAuthQuotaCacheKey {
        provider: "codex",
        home_override: home_key.clone(),
        token_sha256: MISSING_CREDENTIAL_CACHE_SENTINEL.to_owned(),
    };
    if !force_refresh
        && let Ok(guard) = oauth_quota_cache().lock()
        && let Some(cached) = guard.get(&missing_key, now_ms)
    {
        return cached;
    }

    let home_for_blocking = home_norm.clone();
    let Some(cred) = tokio::task::spawn_blocking(move || {
        read_codex_oauth_credential(home_for_blocking.as_deref())
    })
    .await
    .ok()
    .flatten() else {
        if let Ok(mut guard) = oauth_quota_cache().lock() {
            guard.insert(missing_key, None, now_ms, OAUTH_QUOTA_CACHE_TTL_ERR_MS);
        }
        return None;
    };

    let cache_key = OAuthQuotaCacheKey {
        provider: "codex",
        home_override: home_key,
        token_sha256: hash_token_for_cache(&cred.access_token),
    };
    if let Ok(guard) = oauth_quota_cache().lock()
        && let Some(cached) = guard.get_for_refresh(&cache_key, now_ms, force_refresh)
    {
        return cached;
    }

    let outcome = fetch_codex_wham_quota_from_url(CODEX_WHAM_USAGE_URL, &cred, now_ms).await;
    let (result, ttl_ms, rate_limited) = match outcome {
        OAuthFetchOutcome::Ok(telemetry) => (Some(telemetry), OAUTH_QUOTA_CACHE_TTL_OK_MS, false),
        OAuthFetchOutcome::RateLimited { retry_after_ms } => (None, retry_after_ms, true),
        OAuthFetchOutcome::Failed => (None, OAUTH_QUOTA_CACHE_TTL_ERR_MS, false),
    };
    if let Ok(mut guard) = oauth_quota_cache().lock() {
        guard.insert_with_rate_limit(cache_key, result, now_ms, ttl_ms, rate_limited);
    }
    result
}

async fn fetch_codex_wham_quota_cached(
    home_dir_override: Option<&str>,
    now_ms: u64,
    force_refresh: bool,
) -> Option<PlanQuotaTelemetry> {
    let home_norm = home_dir_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let home_key = home_norm.clone().unwrap_or_default();

    if !force_refresh {
        let lookup = oauth_quota_cache()
            .lock()
            .ok()
            .map(|guard| {
                guard.lookup_latest_for_home("codex", &home_key, now_ms, QUOTA_PROBE_STALE_TTL_MS)
            })
            .unwrap_or(CacheLookup::Miss);

        match lookup {
            CacheLookup::Fresh(cached) => return cached,
            CacheLookup::Stale(cached) => {
                if let Some(guard) = oauth_quota_in_flight().try_acquire(("codex", home_key)) {
                    tokio::spawn(async move {
                        let _guard = guard;
                        let _ = refresh_codex_wham_quota(home_norm, now_ms, false).await;
                    });
                }
                return cached;
            }
            CacheLookup::Miss => {
                let handle = tokio::spawn(async move {
                    refresh_codex_wham_quota(home_norm, now_ms, false).await
                });
                return match tokio::time::timeout(
                    Duration::from_millis(COLD_USAGE_PROBE_WAIT_MS),
                    handle,
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    _ => None,
                };
            }
        }
    }

    refresh_codex_wham_quota(home_norm, now_ms, true).await
}

/// 標準の Codex CLI セッションログディレクトリ一覧を返す（`$CODEX_HOME/sessions`, `~/.codex/sessions`）。
fn default_codex_sessions_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(codex_home) = std::env::var("CODEX_HOME") {
        let trimmed = codex_home.trim();
        if !trimmed.is_empty() {
            dirs.push(nexum_drivers::expand_tilde_path(trimmed).join("sessions"));
        }
    }
    if let Some(home_dir) = nexum_drivers::runtime_override::current_home_dir() {
        let candidate = home_dir.join(".codex").join("sessions");
        if !dirs.iter().any(|d| d == &candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

/// 収集済み `rollout-*.jsonl` の最新候補末尾（最大 256 KiB、読み取り専用）から
/// Codex CLI の最新 `event_msg` (`payload.type == "token_count"`) レートリミットを抽出する。
fn read_codex_local_telemetry_from_files(
    files: &[(SystemTime, PathBuf)],
    now_ms: u64,
) -> Option<CodexLocalTelemetry> {
    for (_, path) in files.iter().take(CODEX_MAX_CANDIDATE_FILES) {
        if let Some(bytes) = read_file_tail_readonly(path, CODEX_TAIL_MAX_BYTES)
            && let Some(telemetry) = parse_codex_rate_limits_from_tail(&bytes, now_ms)
        {
            return Some(telemetry);
        }
    }
    None
}

#[cfg(test)]
fn read_codex_local_telemetry_from_dirs(
    dirs: &[PathBuf],
    now_ms: u64,
) -> Option<CodexLocalTelemetry> {
    let files = collect_jsonl_files_bounded(
        dirs,
        CODEX_MAX_SCAN_DEPTH,
        0,
        Some("rollout-"),
        CODEX_MAX_CANDIDATE_FILES,
    );
    read_codex_local_telemetry_from_files(&files, now_ms)
}

fn read_file_tail_readonly(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let sym_meta = std::fs::symlink_metadata(path).ok()?;
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let read_len = len.min(max_bytes);
    let sought_mid_file = len > read_len;
    if sought_mid_file {
        file.seek(SeekFrom::End(-(read_len as i64))).ok()?;
    }
    let mut buf = Vec::with_capacity(read_len as usize);
    file.take(read_len).read_to_end(&mut buf).ok()?;
    if sought_mid_file {
        // 途中シーク時は先頭の途切れ行（UTF-8 マルチバイト途中切断を含む）を破棄する。
        if let Some(newline_pos) = buf.iter().position(|&b| b == b'\n') {
            buf.drain(..=newline_pos);
        } else {
            buf.clear();
        }
    }
    Some(buf)
}

fn normalize_epoch_u64_to_ms(val: u64) -> Option<u64> {
    if val == 0 {
        return None;
    }
    // 10^10 未満は Unix 秒（西暦 2286 年まで）、それ以上は Unix ミリ秒として正規化する。
    if val < 10_000_000_000 {
        Some(val.saturating_mul(1_000))
    } else {
        Some(val)
    }
}

fn normalize_epoch_to_ms(raw: &serde_json::Value) -> Option<u64> {
    let val = if let Some(u) = raw.as_u64() {
        u
    } else if let Some(i) = raw.as_i64() {
        u64::try_from(i).ok()?
    } else {
        let f = raw.as_f64()?;
        if !f.is_finite() || f <= 0.0 {
            return None;
        }
        f.round() as u64
    };
    normalize_epoch_u64_to_ms(val)
}

fn parse_codex_rate_limit_window_raw(
    raw: &CodexRawRateLimitWindow,
    now_ms: u64,
) -> Option<CodexRateLimitWindow> {
    let raw_used = raw.used_percent?;
    if !raw_used.is_finite() || raw_used < 0.0 {
        return None;
    }
    let used_percent = raw_used.clamp(0.0, 100.0);
    let window_minutes = raw.window_minutes;
    let resets_at_ms = raw.resets_at.as_ref().and_then(RawTimestamp::to_epoch_ms);
    if let Some(resets) = resets_at_ms
        && resets <= now_ms
    {
        return None;
    }
    Some(CodexRateLimitWindow {
        used_percent,
        window_minutes,
        resets_at_ms,
    })
}

#[cfg(test)]
fn parse_codex_rate_limit_window(
    val: &serde_json::Value,
    now_ms: u64,
) -> Option<CodexRateLimitWindow> {
    let raw: CodexRawRateLimitWindow = serde_json::from_value(val.clone()).ok()?;
    parse_codex_rate_limit_window_raw(&raw, now_ms)
}

fn parse_codex_rate_limits_from_tail(bytes: &[u8], now_ms: u64) -> Option<CodexLocalTelemetry> {
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') || !trimmed.contains("\"rate_limits\"") {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<CodexLogLine>(trimmed) else {
            continue;
        };
        if parsed.kind.as_deref() != Some("event_msg") {
            continue;
        }
        let Some(payload) = parsed.payload else {
            continue;
        };
        if payload.kind.as_deref() != Some("token_count") {
            continue;
        }
        let Some(rate_limits) = payload.rate_limits else {
            continue;
        };
        let primary = rate_limits
            .primary
            .as_ref()
            .and_then(|v| parse_codex_rate_limit_window_raw(v, now_ms));
        let secondary = rate_limits
            .secondary
            .as_ref()
            .and_then(|v| parse_codex_rate_limit_window_raw(v, now_ms));
        if primary.is_some() || secondary.is_some() {
            return Some(CodexLocalTelemetry { primary, secondary });
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn build_quota_windows(
    _captured_at_ms: u64,
    active_session: Option<&SessionUsageBreakdown>,
    driver_descriptors: &[DriverDescriptor],
    driver_display_map: &HashMap<String, String>,
    rolling_5h: &[RollingDriverUsageRow],
    rolling_7d: &[RollingDriverUsageRow],
    claude_telemetry: Option<&PlanQuotaTelemetry>,
    codex_telemetry: Option<&PlanQuotaTelemetry>,
    agy_telemetry: Option<&[UsageQuotaWindow]>,
) -> Vec<UsageQuotaWindow> {
    let mut windows = Vec::new();

    // 1. ExactLimit: アクティブセッションのハーネス予算上限（context_window は除外）
    if let Some(active) = active_session {
        let provider_display_name =
            format_provider_display_name(&active.driver_id, driver_display_map);

        if let Some(gauge) = active.budget_gauge.as_ref().filter(|g| g.limits_configured) {
            if let Some(cost_g) = gauge.cost_usd.as_ref().filter(|g| g.limit > 0.0) {
                let used_pct = used_percent_from_used_limit(cost_g.used, cost_g.limit);
                windows.push(UsageQuotaWindow {
                    provider_id: active.driver_id.clone(),
                    provider_display_name: provider_display_name.clone(),
                    window_id: "harness_cost".to_owned(),
                    window_label: "ハーネス予算 (コスト)".to_owned(),
                    measure_kind: QuotaWindowMeasureKind::ExactLimit,
                    remaining_percent: Some((100.0 - used_pct).clamp(0.0, 100.0)),
                    used_percent: Some(used_pct),
                    source_kind: Some(QuotaWindowSourceKind::HarnessBudget),
                    used_value: (cost_g.used * 1_000_000.0).max(0.0).round() as u64,
                    limit_value: Some((cost_g.limit * 1_000_000.0).max(0.0).round() as u64),
                    value_unit: "microdollars".to_owned(),
                    resets_at_ms: None,
                });
            }
            if let Some(tok_g) = gauge.input_tokens.as_ref().filter(|g| g.limit > 0.0) {
                let used_pct = used_percent_from_used_limit(tok_g.used, tok_g.limit);
                windows.push(UsageQuotaWindow {
                    provider_id: active.driver_id.clone(),
                    provider_display_name: provider_display_name.clone(),
                    window_id: "harness_input_tokens".to_owned(),
                    window_label: "ハーネス予算 (入力トークン)".to_owned(),
                    measure_kind: QuotaWindowMeasureKind::ExactLimit,
                    remaining_percent: Some((100.0 - used_pct).clamp(0.0, 100.0)),
                    used_percent: Some(used_pct),
                    source_kind: Some(QuotaWindowSourceKind::HarnessBudget),
                    used_value: tok_g.used.max(0.0).round() as u64,
                    limit_value: Some(tok_g.limit.max(0.0).round() as u64),
                    value_unit: "tokens".to_owned(),
                    resets_at_ms: None,
                });
            }
            if let Some(turn_g) = gauge.turns.as_ref().filter(|g| g.limit > 0.0) {
                let used_pct = used_percent_from_used_limit(turn_g.used, turn_g.limit);
                windows.push(UsageQuotaWindow {
                    provider_id: active.driver_id.clone(),
                    provider_display_name: provider_display_name.clone(),
                    window_id: "harness_turns".to_owned(),
                    window_label: "ハーネス予算 (ターン)".to_owned(),
                    measure_kind: QuotaWindowMeasureKind::ExactLimit,
                    remaining_percent: Some((100.0 - used_pct).clamp(0.0, 100.0)),
                    used_percent: Some(used_pct),
                    source_kind: Some(QuotaWindowSourceKind::HarnessBudget),
                    used_value: turn_g.used.max(0.0).round() as u64,
                    limit_value: Some(turn_g.limit.max(0.0).round() as u64),
                    value_unit: "turns".to_owned(),
                    resets_at_ms: None,
                });
            }
        }
    }

    // 2. 外部定額 CLI ドライバーの 5h / 週間枠（Codex / Antigravity 公式テレメトリ優先・その他は観測フォールバック）
    let rolling_5h_map: HashMap<&str, &RollingDriverUsageRow> = rolling_5h
        .iter()
        .map(|r| (r.driver_id.as_str(), r))
        .collect();
    let rolling_7d_map: HashMap<&str, &RollingDriverUsageRow> = rolling_7d
        .iter()
        .map(|r| (r.driver_id.as_str(), r))
        .collect();

    let mut cli_driver_ids: BTreeSet<String> = BTreeSet::new();
    for d in driver_descriptors {
        if d.capabilities.auth_layer == AuthLayer::PlanCli && d.availability.available {
            cli_driver_ids.insert(d.driver_id.clone());
        }
    }
    for r in rolling_7d {
        if r.driver_id != BUILTIN_HARNESS_DRIVER_ID && r.driver_id != "mock" {
            let is_mock = driver_descriptors
                .iter()
                .find(|d| d.driver_id == r.driver_id)
                .map(|d| d.capabilities.auth_layer == AuthLayer::Mock)
                .unwrap_or(false);
            let exclusive_cache = is_exclusive_cache_input(&r.driver_id, None);
            let (_, processed_7d) = compute_processed_tokens(
                r.input_tokens,
                r.cached_input_tokens,
                r.cache_creation_input_tokens,
                r.output_tokens,
                exclusive_cache,
            );
            if !is_mock && processed_7d > 0 {
                cli_driver_ids.insert(r.driver_id.clone());
            }
        }
    }
    if codex_telemetry.is_some() && !cli_driver_ids.iter().any(|id| is_codex_driver_id(id)) {
        let codex_id = driver_descriptors
            .iter()
            .find(|d| is_codex_driver_id(&d.driver_id))
            .map(|d| d.driver_id.clone())
            .unwrap_or_else(|| "acp:codex".to_owned());
        cli_driver_ids.insert(codex_id);
    }
    if claude_telemetry.is_some() && !cli_driver_ids.iter().any(|id| is_claude_driver_id(id)) {
        let claude_id = driver_descriptors
            .iter()
            .find(|d| is_claude_driver_id(&d.driver_id))
            .map(|d| d.driver_id.clone())
            .unwrap_or_else(|| "claude-cli".to_owned());
        cli_driver_ids.insert(claude_id);
    }

    let has_agy_official = agy_telemetry.is_some_and(|w| !w.is_empty());
    if let Some(agy_windows) = agy_telemetry.filter(|w| !w.is_empty()) {
        for win in agy_windows {
            let mut adjusted = win.clone();
            adjusted.provider_display_name =
                format_provider_display_name(&win.provider_id, driver_display_map);
            windows.push(adjusted);
        }
    }

    for driver_id in cli_driver_ids {
        if has_agy_official && (driver_id == "acp:agy" || driver_id == "antigravity") {
            continue;
        }
        let display_name = format_provider_display_name(&driver_id, driver_display_map);
        let exclusive_cache = is_exclusive_cache_input(&driver_id, None);
        let driver_telemetry = if is_codex_driver_id(&driver_id) {
            codex_telemetry
        } else if is_claude_driver_id(&driver_id) {
            claude_telemetry
        } else {
            None
        };

        let (used_5h, resets_5h) = match rolling_5h_map.get(driver_id.as_str()) {
            Some(row) => {
                let (_, processed) = compute_processed_tokens(
                    row.input_tokens,
                    row.cached_input_tokens,
                    row.cache_creation_input_tokens,
                    row.output_tokens,
                    exclusive_cache,
                );
                let resets = if processed > 0 {
                    row.oldest_event_at_ms
                        .map(|t| t.saturating_add(ROLLING_5H_MS))
                } else {
                    None
                };
                (processed, resets)
            }
            None => (0, None),
        };

        let (used_7d, resets_7d) = match rolling_7d_map.get(driver_id.as_str()) {
            Some(row) => {
                let (_, processed) = compute_processed_tokens(
                    row.input_tokens,
                    row.cached_input_tokens,
                    row.cache_creation_input_tokens,
                    row.output_tokens,
                    exclusive_cache,
                );
                let resets = if processed > 0 {
                    row.oldest_event_at_ms
                        .map(|t| t.saturating_add(ROLLING_7D_MS))
                } else {
                    None
                };
                (processed, resets)
            }
            None => (0, None),
        };

        let primary_win = driver_telemetry.and_then(|t| t.primary);
        let (measure_5h, used_pct_5h, rem_pct_5h, source_5h, eff_resets_5h) = match primary_win {
            Some(win) => (
                QuotaWindowMeasureKind::ExactLimit,
                Some(win.used_percent),
                Some((100.0 - win.used_percent).clamp(0.0, 100.0)),
                Some(QuotaWindowSourceKind::OfficialTelemetry),
                if win.used_percent > 0.0 {
                    win.resets_at_ms.or(resets_5h)
                } else {
                    win.resets_at_ms
                },
            ),
            None => (
                QuotaWindowMeasureKind::ObservedWindowOnly,
                None,
                None,
                Some(QuotaWindowSourceKind::ObservedFallback),
                resets_5h,
            ),
        };

        windows.push(UsageQuotaWindow {
            provider_id: driver_id.clone(),
            provider_display_name: display_name.clone(),
            window_id: "5h".to_owned(),
            window_label: "セッション (5h)".to_owned(),
            measure_kind: measure_5h,
            remaining_percent: rem_pct_5h,
            used_percent: used_pct_5h,
            source_kind: source_5h,
            used_value: used_5h,
            limit_value: None,
            value_unit: "tokens".to_owned(),
            resets_at_ms: eff_resets_5h,
        });

        let secondary_win = driver_telemetry.and_then(|t| t.secondary);
        let (measure_7d, used_pct_7d, rem_pct_7d, source_7d, eff_resets_7d) = match secondary_win {
            Some(win) => (
                QuotaWindowMeasureKind::ExactLimit,
                Some(win.used_percent),
                Some((100.0 - win.used_percent).clamp(0.0, 100.0)),
                Some(QuotaWindowSourceKind::OfficialTelemetry),
                if win.used_percent > 0.0 {
                    win.resets_at_ms.or(resets_7d)
                } else {
                    win.resets_at_ms
                },
            ),
            None => (
                QuotaWindowMeasureKind::ObservedWindowOnly,
                None,
                None,
                Some(QuotaWindowSourceKind::ObservedFallback),
                resets_7d,
            ),
        };

        windows.push(UsageQuotaWindow {
            provider_id: driver_id,
            provider_display_name: display_name,
            window_id: "weekly".to_owned(),
            window_label: "週間 (7d)".to_owned(),
            measure_kind: measure_7d,
            remaining_percent: rem_pct_7d,
            used_percent: used_pct_7d,
            source_kind: source_7d,
            used_value: used_7d,
            limit_value: None,
            value_unit: "tokens".to_owned(),
            resets_at_ms: eff_resets_7d,
        });
    }

    windows
}

#[cfg(test)]
mod tests {
    use nexum_contracts::{
        DriverAvailability, DriverCapabilities, ProviderAdapterKind, ProviderModelPreset,
        UsageMetricsBucket,
    };
    use nexum_storage::{UsageWindowBucketRow, UsageWindowSessionRef};

    use super::*;

    fn sample_providers() -> Vec<ProviderPresetDescriptor> {
        vec![
            ProviderPresetDescriptor {
                provider_id: "openai".to_owned(),
                display_name: "OpenAI".to_owned(),
                adapter_kind: ProviderAdapterKind::OpenAi,
                auth_scheme: ProviderAuthScheme::KeyringApiKey,
                default_endpoint: None,
                models: vec![ProviderModelPreset {
                    model_id: "gpt-4.1".to_owned(),
                    display_name: "GPT-4.1".to_owned(),
                    context_window_tokens: 1_047_576,
                    supports_reasoning: false,
                    input_cost_per_million_usd: Some(2.0),
                    output_cost_per_million_usd: Some(8.0),
                }],
            },
            ProviderPresetDescriptor {
                provider_id: "anthropic".to_owned(),
                display_name: "Anthropic".to_owned(),
                adapter_kind: ProviderAdapterKind::Anthropic,
                auth_scheme: ProviderAuthScheme::KeyringApiKey,
                default_endpoint: None,
                models: vec![ProviderModelPreset {
                    model_id: "claude-sonnet-4-5".to_owned(),
                    display_name: "Claude Sonnet 4.5".to_owned(),
                    context_window_tokens: 200_000,
                    supports_reasoning: true,
                    input_cost_per_million_usd: Some(3.0),
                    output_cost_per_million_usd: Some(15.0),
                }],
            },
        ]
    }

    fn make_cli_driver(id: &str, name: &str, available: bool) -> DriverDescriptor {
        DriverDescriptor {
            driver_id: id.to_owned(),
            display_name: name.to_owned(),
            capabilities: DriverCapabilities {
                auth_layer: AuthLayer::PlanCli,
                supports_streaming: true,
                supports_native_resume: true,
                supports_fork_session: false,
                supports_cancel: true,
                supports_remote_target: false,
                supports_mid_turn_steer: false,
            },
            availability: DriverAvailability {
                available,
                resolved_command: None,
                reason: None,
            },
        }
    }

    #[test]
    fn continuous_zero_filled_series_lengths_for_all_periods() {
        // 2026-06-15 12:30:00 UTC
        let now_ms =
            (days_from_civil(2026, 6, 15) as u64) * MS_PER_DAY + 12 * MS_PER_HOUR + 1_800_000;
        let empty = UsageWindowQueryResult::default();

        for (period, expected_len) in [
            (UsagePeriod::Last24h, 24usize),
            (UsagePeriod::Last7d, 7),
            (UsagePeriod::Last30d, 30),
            (UsagePeriod::Last90d, 90),
        ] {
            let spec = compute_period_window(period, now_ms, 0, now_ms, now_ms);
            let out =
                aggregate_window_metrics(&empty, spec, 0, |_, d, m, _, _| ResolvedModelMeta {
                    provider_id: d.to_owned(),
                    provider_display_name: d.to_owned(),
                    model_id: m.unwrap_or("unknown").to_owned(),
                    model_display_name: m.unwrap_or("unknown").to_owned(),
                    pricing: None,
                });
            assert_eq!(out.daily_series.len(), expected_len, "period={period:?}");
            assert!(out.daily_series.iter().all(|p| {
                p.total_cost_microdollars == 0
                    && p.total_processed_tokens == 0
                    && p.providers.is_empty()
            }));
        }
    }

    #[test]
    fn timezone_offset_boundary_maps_utc_evening_to_next_local_day() {
        // 2026-06-15 15:30:00 UTC -> JST (tz_offset_minutes = -540) では 2026-06-16 00:30:00
        let utc_ms =
            (days_from_civil(2026, 6, 15) as u64) * MS_PER_DAY + 15 * MS_PER_HOUR + 1_800_000;
        let jst_offset = -540;
        let jst_day = utc_to_local_bucket_index(utc_ms, jst_offset, UsageBucketGranularity::Daily);
        let utc_day = utc_to_local_bucket_index(utc_ms, 0, UsageBucketGranularity::Daily);

        assert_eq!(
            format_bucket_date_key(utc_day, UsageBucketGranularity::Daily),
            "2026-06-15"
        );
        assert_eq!(
            format_bucket_date_key(jst_day, UsageBucketGranularity::Daily),
            "2026-06-16"
        );

        // 極端なオフセットは -840..=840 にクランプされる
        assert_eq!(clamp_tz_offset_minutes(-2000), -840);
        assert_eq!(clamp_tz_offset_minutes(2000), 840);
    }

    #[test]
    fn aggregation_computes_cache_savings_shares_and_unpriced_models() {
        let providers = sample_providers();
        let display_map = HashMap::from([
            ("claude".to_owned(), "Claude".to_owned()),
            ("codex".to_owned(), "Codex".to_owned()),
            ("custom-cli".to_owned(), "Custom CLI".to_owned()),
        ]);
        let day_idx = days_from_civil(2026, 6, 15);
        let now_ms = (day_idx as u64) * MS_PER_DAY + 10 * MS_PER_HOUR;
        let spec = compute_period_window(UsagePeriod::Last7d, now_ms, 0, now_ms, now_ms);

        let query = UsageWindowQueryResult {
            rows: vec![
                // Claude Sonnet 4.5 (CLI 定額・cost_microdollars 未報告・Anthropic 排他報告):
                // input=1_000_000 (非キャッシュ分), cached=800_000, cache_write=100_000, output=50_000
                // rates: in=$3.0, cr=$0.3, cw=$3.75, out=$15.0
                // in_cost = 3_000_000, cr_cost = 240_000, cw_cost = 375_000, out_cost = 750_000 => total = 4_365_000
                // cache_savings = 800_000 * (3.0 - 0.3) = 2_160_000
                UsageWindowBucketRow {
                    bucket_index: day_idx,
                    bucket_start_ms: (day_idx as u64) * MS_PER_DAY,
                    workspace_id: "ws1".to_owned(),
                    driver_id: "claude".to_owned(),
                    model_override: Some("claude-sonnet-4-5".to_owned()),
                    harness_name: None,
                    harness_role: None,
                    event_count: 2,
                    input_tokens: 1_000_000,
                    output_tokens: 50_000,
                    cached_input_tokens: 800_000,
                    cache_creation_input_tokens: 100_000,
                    reported_cost_microdollars: 0,
                    reported_cost_event_count: 0,
                    unreported_input_tokens: 1_000_000,
                    unreported_output_tokens: 50_000,
                    unreported_cached_input_tokens: 800_000,
                    unreported_cache_creation_input_tokens: 100_000,
                },
                // Codex GPT-5.4: in=200_000 (cached=0), out=100_000
                // rates: in=$1.25, out=$10.0 => in_cost=250_000, out_cost=1_000_000 => total=1_250_000
                UsageWindowBucketRow {
                    bucket_index: day_idx - 1,
                    bucket_start_ms: ((day_idx - 1) as u64) * MS_PER_DAY,
                    workspace_id: "ws1".to_owned(),
                    driver_id: "codex".to_owned(),
                    model_override: Some("gpt-5.4".to_owned()),
                    harness_name: None,
                    harness_role: None,
                    event_count: 1,
                    input_tokens: 200_000,
                    output_tokens: 100_000,
                    cached_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                    reported_cost_microdollars: 0,
                    reported_cost_event_count: 0,
                    unreported_input_tokens: 200_000,
                    unreported_output_tokens: 100_000,
                    unreported_cached_input_tokens: 0,
                    unreported_cache_creation_input_tokens: 0,
                },
                // 未知モデル: pricing_known = false, unpriced_tokens = 150_000
                UsageWindowBucketRow {
                    bucket_index: day_idx,
                    bucket_start_ms: (day_idx as u64) * MS_PER_DAY,
                    workspace_id: "ws1".to_owned(),
                    driver_id: "custom-cli".to_owned(),
                    model_override: Some("mystery-model-9000".to_owned()),
                    harness_name: None,
                    harness_role: None,
                    event_count: 1,
                    input_tokens: 100_000,
                    output_tokens: 50_000,
                    cached_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                    reported_cost_microdollars: 0,
                    reported_cost_event_count: 0,
                    unreported_input_tokens: 100_000,
                    unreported_output_tokens: 50_000,
                    unreported_cached_input_tokens: 0,
                    unreported_cache_creation_input_tokens: 0,
                },
            ],
            sessions: vec![
                UsageWindowSessionRef {
                    session_id: "s1".to_owned(),
                    workspace_id: "ws1".to_owned(),
                    driver_id: "claude".to_owned(),
                    model_override: Some("claude-sonnet-4-5".to_owned()),
                    harness_name: None,
                    harness_role: None,
                },
                UsageWindowSessionRef {
                    session_id: "s2".to_owned(),
                    workspace_id: "ws1".to_owned(),
                    driver_id: "codex".to_owned(),
                    model_override: Some("gpt-5.4".to_owned()),
                    harness_name: None,
                    harness_role: None,
                },
                UsageWindowSessionRef {
                    session_id: "s3".to_owned(),
                    workspace_id: "ws1".to_owned(),
                    driver_id: "custom-cli".to_owned(),
                    model_override: Some("mystery-model-9000".to_owned()),
                    harness_name: None,
                    harness_role: None,
                },
            ],
            turn_count: 4,
        };

        let mut harness_cache = HashMap::new();
        let workspace_roots = HashMap::new();
        let out = aggregate_window_metrics(&query, spec, 0, |ws, d, m, hn, hr| {
            resolve_row_model_meta(
                ws,
                d,
                m,
                hn,
                hr,
                &providers,
                &display_map,
                &workspace_roots,
                &mut harness_cache,
            )
        });

        assert_eq!(out.window_totals.session_count, 3);
        assert_eq!(out.window_totals.turn_count, 4);
        assert_eq!(out.window_totals.uncached_input_tokens, 1_300_000);
        assert_eq!(out.window_totals.input_cost_microdollars, 3_250_000);
        assert_eq!(out.window_totals.cache_read_cost_microdollars, 240_000);
        assert_eq!(out.window_totals.cache_write_cost_microdollars, 375_000);
        assert_eq!(out.window_totals.output_cost_microdollars, 1_750_000);
        assert_eq!(out.window_totals.total_cost_microdollars, 5_615_000);
        assert_eq!(out.window_totals.cache_savings_microdollars, 2_160_000);
        assert_eq!(out.window_totals.unpriced_tokens, 150_000);

        // プロバイダー・モデル別シェア合計が 1.0 かつ NaN ゼロ
        let provider_cost_sum: f64 = out.by_provider.iter().map(|p| p.cost_share_ratio).sum();
        let provider_tok_sum: f64 = out.by_provider.iter().map(|p| p.token_share_ratio).sum();
        let model_cost_sum: f64 = out.by_model.iter().map(|m| m.cost_share_ratio).sum();
        let model_tok_sum: f64 = out.by_model.iter().map(|m| m.token_share_ratio).sum();
        assert!((provider_cost_sum - 1.0).abs() < 1e-9);
        assert!((provider_tok_sum - 1.0).abs() < 1e-9);
        assert!((model_cost_sum - 1.0).abs() < 1e-9);
        assert!((model_tok_sum - 1.0).abs() < 1e-9);

        let unknown_model = out
            .by_model
            .iter()
            .find(|m| m.model_id == "mystery-model-9000")
            .expect("unknown model present");
        assert!(!unknown_model.pricing_known);
        assert_eq!(unknown_model.cost_microdollars, 0);

        let claude_model = out
            .by_model
            .iter()
            .find(|m| m.model_id == "claude-sonnet-4-5")
            .expect("claude model present");
        assert!(claude_model.pricing_known);
        assert_eq!(claude_model.cost_microdollars, 4_365_000);

        // 7日間の連続系列（うちデータがない日は 0 埋め）
        assert_eq!(out.daily_series.len(), 7);
        assert_eq!(out.daily_series[0].total_processed_tokens, 0);
        assert_eq!(out.daily_series[5].total_cost_microdollars, 1_250_000);
        assert_eq!(out.daily_series[6].total_cost_microdollars, 4_365_000);
    }

    #[test]
    fn quota_windows_distinguish_exact_limits_and_observed_cli_windows() {
        let now_ms = 1_780_000_000_000u64;
        let active = SessionUsageBreakdown {
            session_id: "s_harness".to_owned(),
            workspace_id: "ws1".to_owned(),
            title: "Harness".to_owned(),
            driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
            auth_layer: AuthLayer::ApiKeyOrIam,
            model_label: Some("anthropic::claude-sonnet-4-5".to_owned()),
            metrics: UsageMetricsBucket {
                turn_count: 2,
                input_tokens: 40_000,
                output_tokens: 5_000,
                cached_input_tokens: 0,
                cache_creation_input_tokens: 0,
                estimated_cost_usd: 0.25,
                unpriced_tokens: 0,
            },
            compaction_count: 0,
            budget_gauge: Some(SessionBudgetGauge {
                harness_name: "budget".to_owned(),
                limits_configured: true,
                turns: Some(build_budget_gauge_item(2.0, 10.0)),
                input_tokens: Some(build_budget_gauge_item(40_000.0, 100_000.0)),
                cost_usd: Some(build_budget_gauge_item(0.25, 1.0)),
            }),
        };

        let drivers = vec![
            make_cli_driver("codex", "Codex", true),
            make_cli_driver("claude", "Claude", true),
            make_cli_driver("antigravity", "Antigravity", false),
        ];
        let display_map: HashMap<String, String> = drivers
            .iter()
            .map(|d| (d.driver_id.clone(), d.display_name.clone()))
            .collect();

        let rolling_5h = vec![RollingDriverUsageRow {
            driver_id: "codex".to_owned(),
            session_count: 1,
            event_count: 3,
            turn_count: 3,
            input_tokens: 50_000,
            output_tokens: 10_000,
            cached_input_tokens: 20_000,
            cache_creation_input_tokens: 0,
            reported_cost_microdollars: 0,
            oldest_event_at_ms: Some(now_ms - 3_600_000),
        }];
        let rolling_7d = vec![RollingDriverUsageRow {
            driver_id: "codex".to_owned(),
            session_count: 2,
            event_count: 10,
            turn_count: 10,
            input_tokens: 500_000,
            output_tokens: 100_000,
            cached_input_tokens: 200_000,
            cache_creation_input_tokens: 0,
            reported_cost_microdollars: 0,
            oldest_event_at_ms: Some(now_ms - 2 * MS_PER_DAY),
        }];

        let windows = build_quota_windows(
            now_ms,
            Some(&active),
            &drivers,
            &display_map,
            &rolling_5h,
            &rolling_7d,
            None,
            None,
            None,
        );

        let harness_cost = windows
            .iter()
            .find(|w| w.window_id == "harness_cost")
            .expect("harness_cost");
        assert_eq!(
            harness_cost.measure_kind,
            QuotaWindowMeasureKind::ExactLimit
        );
        assert_eq!(
            harness_cost.source_kind,
            Some(QuotaWindowSourceKind::HarnessBudget)
        );
        assert!((harness_cost.used_percent.expect("used_pct") - 25.0).abs() < 1e-6);
        assert!((harness_cost.remaining_percent.expect("pct") - 75.0).abs() < 1e-6);

        // context_window は上限タブから完全除外される
        assert!(
            windows.iter().all(|w| w.window_id != "context_window"),
            "context_window must never be emitted"
        );

        let codex_5h = windows
            .iter()
            .find(|w| w.provider_id == "codex" && w.window_id == "5h")
            .expect("codex 5h");
        assert_eq!(
            codex_5h.measure_kind,
            QuotaWindowMeasureKind::ObservedWindowOnly
        );
        assert_eq!(codex_5h.used_percent, None);
        assert_eq!(codex_5h.remaining_percent, None);
        assert_eq!(
            codex_5h.source_kind,
            Some(QuotaWindowSourceKind::ObservedFallback)
        );
        assert_eq!(codex_5h.used_value, 60_000);
        assert_eq!(
            codex_5h.resets_at_ms,
            Some((now_ms - 3_600_000) + ROLLING_5H_MS)
        );

        let codex_weekly = windows
            .iter()
            .find(|w| w.provider_id == "codex" && w.window_id == "weekly")
            .expect("codex weekly");
        assert_eq!(
            codex_weekly.measure_kind,
            QuotaWindowMeasureKind::ObservedWindowOnly
        );
        assert_eq!(codex_weekly.used_percent, None);
        assert_eq!(codex_weekly.remaining_percent, None);
        assert_eq!(
            codex_weekly.source_kind,
            Some(QuotaWindowSourceKind::ObservedFallback)
        );
        assert_eq!(codex_weekly.used_value, 600_000);
        assert_eq!(
            codex_weekly.resets_at_ms,
            Some((now_ms - 2 * MS_PER_DAY) + ROLLING_7D_MS)
        );

        // 利用可能な Claude CLI も 0 消費でも ObservedWindowOnly（偽の 100% なし）として返る
        let claude_5h = windows
            .iter()
            .find(|w| w.provider_id == "claude" && w.window_id == "5h")
            .expect("claude 5h");
        assert_eq!(
            claude_5h.measure_kind,
            QuotaWindowMeasureKind::ObservedWindowOnly
        );
        assert_eq!(claude_5h.used_percent, None);
        assert_eq!(claude_5h.remaining_percent, None);
        assert_eq!(
            claude_5h.source_kind,
            Some(QuotaWindowSourceKind::ObservedFallback)
        );
        assert_eq!(claude_5h.used_value, 0);
        assert_eq!(claude_5h.resets_at_ms, None);
    }

    #[test]
    fn context_window_is_excluded_and_harness_used_percent_clamps_correctly() {
        // uncached_input_tokens: Claude は input >= cached でも減算しない、Codex は減算する
        assert_eq!(
            compute_uncached_input_tokens(500_000, 400_000, true),
            500_000
        );
        assert_eq!(
            compute_uncached_input_tokens(500_000, 400_000, false),
            100_000
        );

        // used_percent_from_used_limit の境界値検証（0%, 25%, 100%, 超過クランプ 100%）
        assert!((used_percent_from_used_limit(0.0, 100.0) - 0.0).abs() < 1e-6);
        assert!((used_percent_from_used_limit(25.0, 100.0) - 25.0).abs() < 1e-6);
        assert!((used_percent_from_used_limit(100.0, 100.0) - 100.0).abs() < 1e-6);
        assert!((used_percent_from_used_limit(250.0, 100.0) - 100.0).abs() < 1e-6);

        let now_ms = 1_780_000_000_000u64;
        let active_harness = SessionUsageBreakdown {
            session_id: "s_harness_clamp".to_owned(),
            workspace_id: "ws1".to_owned(),
            title: "Harness Clamp".to_owned(),
            driver_id: BUILTIN_HARNESS_DRIVER_ID.to_owned(),
            auth_layer: AuthLayer::ApiKeyOrIam,
            model_label: Some("openai::gpt-4.1".to_owned()),
            metrics: UsageMetricsBucket {
                turn_count: 15,
                input_tokens: 100_000,
                output_tokens: 5_000,
                cached_input_tokens: 0,
                cache_creation_input_tokens: 0,
                estimated_cost_usd: 0.0,
                unpriced_tokens: 0,
            },
            compaction_count: 0,
            budget_gauge: Some(SessionBudgetGauge {
                harness_name: "default".to_owned(),
                limits_configured: true,
                cost_usd: Some(build_budget_gauge_item(0.0, 10.0)),
                input_tokens: Some(build_budget_gauge_item(100_000.0, 100_000.0)),
                turns: Some(build_budget_gauge_item(15.0, 10.0)),
            }),
        };
        let display_map = HashMap::new();
        let windows = build_quota_windows(
            now_ms,
            Some(&active_harness),
            &[],
            &display_map,
            &[],
            &[],
            None,
            None,
            None,
        );

        assert!(windows.iter().all(|w| w.window_id != "context_window"));

        let cost = windows
            .iter()
            .find(|w| w.window_id == "harness_cost")
            .expect("harness_cost");
        assert!((cost.used_percent.expect("cost used_pct") - 0.0).abs() < 1e-6);
        assert!((cost.remaining_percent.expect("cost rem_pct") - 100.0).abs() < 1e-6);
        assert_eq!(cost.source_kind, Some(QuotaWindowSourceKind::HarnessBudget));

        let tokens = windows
            .iter()
            .find(|w| w.window_id == "harness_input_tokens")
            .expect("harness_input_tokens");
        assert!((tokens.used_percent.expect("tokens used_pct") - 100.0).abs() < 1e-6);
        assert!((tokens.remaining_percent.expect("tokens rem_pct") - 0.0).abs() < 1e-6);
        assert_eq!(
            tokens.source_kind,
            Some(QuotaWindowSourceKind::HarnessBudget)
        );

        let turns = windows
            .iter()
            .find(|w| w.window_id == "harness_turns")
            .expect("harness_turns");
        assert!((turns.used_percent.expect("turns used_pct") - 100.0).abs() < 1e-6);
        assert!((turns.remaining_percent.expect("turns rem_pct") - 0.0).abs() < 1e-6);
        assert_eq!(
            turns.source_kind,
            Some(QuotaWindowSourceKind::HarnessBudget)
        );
    }

    #[test]
    fn codex_local_telemetry_parses_rollout_tail_and_handles_fallback_cases() {
        let now_ms = 1_780_000_000_000u64;
        let future_5h_sec = (now_ms + 3 * MS_PER_HOUR) / 1_000;
        let future_weekly_sec = (now_ms + 5 * MS_PER_DAY) / 1_000;
        let expired_sec = (now_ms - MS_PER_HOUR) / 1_000;

        let tmp_root = std::env::temp_dir().join(format!(
            "nexum-codex-telemetry-test-{}-{}",
            std::process::id(),
            unix_time_ms()
        ));
        let sessions_dir = tmp_root.join("2026").join("12").join("16");
        std::fs::create_dir_all(&sessions_dir).expect("create temp sessions dir");

        // 破損行 + 古い token_count + 最新 token_count を含む合成 rollout JSONL
        let rollout_path = sessions_dir.join("rollout-2026-12-16T01-00-00.jsonl");
        let lines = [
            r#"{"type":"session_meta","payload":{"id":"s1"}}"#.to_owned(),
            "{corrupted json line".to_owned(),
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":12.5,"window_minutes":300,"resets_at":{future_5h_sec}}},"secondary":{{"used_percent":20.0,"window_minutes":10080,"resets_at":{future_weekly_sec}}}}}}}}}"#
            ),
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":37.5,"window_minutes":300,"resets_at":{future_5h_sec}}},"secondary":{{"used_percent":62.0,"window_minutes":10080,"resets_at":{future_weekly_sec}}}}}}}}}"#
            ),
            "trailing broken line without brace".to_owned(),
        ];
        std::fs::write(&rollout_path, lines.join("\n")).expect("write rollout jsonl");

        let telemetry =
            read_codex_local_telemetry_from_dirs(std::slice::from_ref(&tmp_root), now_ms)
                .expect("telemetry parsed");
        let primary = telemetry.primary.expect("primary");
        assert!((primary.used_percent - 37.5).abs() < 1e-6);
        assert_eq!(primary.resets_at_ms, Some(future_5h_sec * 1_000));
        let secondary = telemetry.secondary.expect("secondary");
        assert!((secondary.used_percent - 62.0).abs() < 1e-6);
        assert_eq!(secondary.resets_at_ms, Some(future_weekly_sec * 1_000));

        // build_quota_windows に渡すと Codex は ExactLimit + OfficialTelemetry、Claude は ObservedFallback
        let drivers = vec![
            DriverDescriptor {
                driver_id: "acp:codex".to_owned(),
                display_name: "Codex".to_owned(),
                capabilities: DriverCapabilities {
                    supports_streaming: true,
                    supports_native_resume: true,
                    supports_fork_session: false,
                    supports_cancel: true,
                    supports_remote_target: false,
                    auth_layer: AuthLayer::PlanCli,
                    supports_mid_turn_steer: false,
                },
                availability: DriverAvailability {
                    available: true,
                    resolved_command: Some("codex".to_owned()),
                    reason: None,
                },
            },
            DriverDescriptor {
                driver_id: "claude-cli".to_owned(),
                display_name: "Claude".to_owned(),
                capabilities: DriverCapabilities {
                    supports_streaming: true,
                    supports_native_resume: true,
                    supports_fork_session: true,
                    supports_cancel: true,
                    supports_remote_target: false,
                    auth_layer: AuthLayer::PlanCli,
                    supports_mid_turn_steer: false,
                },
                availability: DriverAvailability {
                    available: true,
                    resolved_command: Some("claude".to_owned()),
                    reason: None,
                },
            },
        ];
        let display_map = HashMap::new();
        let windows = build_quota_windows(
            now_ms,
            None,
            &drivers,
            &display_map,
            &[],
            &[],
            None,
            Some(&telemetry),
            None,
        );

        let codex_5h = windows
            .iter()
            .find(|w| w.provider_id == "acp:codex" && w.window_id == "5h")
            .expect("codex 5h");
        assert_eq!(codex_5h.measure_kind, QuotaWindowMeasureKind::ExactLimit);
        assert_eq!(
            codex_5h.source_kind,
            Some(QuotaWindowSourceKind::OfficialTelemetry)
        );
        assert!((codex_5h.used_percent.expect("used") - 37.5).abs() < 1e-6);
        assert!((codex_5h.remaining_percent.expect("rem") - 62.5).abs() < 1e-6);
        assert_eq!(codex_5h.resets_at_ms, Some(future_5h_sec * 1_000));

        let codex_weekly = windows
            .iter()
            .find(|w| w.provider_id == "acp:codex" && w.window_id == "weekly")
            .expect("codex weekly");
        assert_eq!(
            codex_weekly.measure_kind,
            QuotaWindowMeasureKind::ExactLimit
        );
        assert_eq!(
            codex_weekly.source_kind,
            Some(QuotaWindowSourceKind::OfficialTelemetry)
        );
        assert!((codex_weekly.used_percent.expect("used") - 62.0).abs() < 1e-6);
        assert!((codex_weekly.remaining_percent.expect("rem") - 38.0).abs() < 1e-6);

        let claude_5h = windows
            .iter()
            .find(|w| w.provider_id == "claude-cli" && w.window_id == "5h")
            .expect("claude 5h");
        assert_eq!(
            claude_5h.measure_kind,
            QuotaWindowMeasureKind::ObservedWindowOnly
        );
        assert_eq!(
            claude_5h.source_kind,
            Some(QuotaWindowSourceKind::ObservedFallback)
        );
        assert_eq!(claude_5h.used_percent, None);

        // 期限切れのテレメトリは無視されて None を返す
        let expired_line = format!(
            r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":99.0,"window_minutes":300,"resets_at":{expired_sec}}},"secondary":{{"used_percent":88.0,"window_minutes":10080,"resets_at":{expired_sec}}}}}}}}}"#
        );
        std::fs::write(&rollout_path, expired_line).expect("write expired rollout");
        assert!(
            read_codex_local_telemetry_from_dirs(std::slice::from_ref(&tmp_root), now_ms).is_none()
        );

        // 不在ディレクトリでもパニックせず None を返す
        let missing = tmp_root.join("nonexistent-dir");
        assert!(read_codex_local_telemetry_from_dirs(&[missing], now_ms).is_none());

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn today_and_this_month_respect_local_tz_boundaries_and_clamped_query_start() {
        // 2026-05-31 16:30:00 UTC:
        //   JST (UTC+9, offset=-540): 2026-06-01 01:30:00 -> 当日 00:00 = 2026-05-31 15:00 UTC, 当月 1 日 = 2026-05-31 15:00 UTC
        //   PDT (UTC-7, offset=+420): 2026-05-31 09:30:00 -> 当日 00:00 = 2026-05-31 07:00 UTC, 当月 1 日 = 2026-05-01 07:00 UTC
        let may31_utc = (days_from_civil(2026, 5, 31) as u64) * MS_PER_DAY;
        let may01_utc = (days_from_civil(2026, 5, 1) as u64) * MS_PER_DAY;
        let now_ms = may31_utc + 16 * MS_PER_HOUR + 1_800_000;

        let jst = -540;
        assert_eq!(
            local_start_of_day_utc_ms(now_ms, jst),
            may31_utc + 15 * MS_PER_HOUR
        );
        assert_eq!(
            local_start_of_month_utc_ms(now_ms, jst),
            may31_utc + 15 * MS_PER_HOUR
        );

        let pdt = 420;
        assert_eq!(
            local_start_of_day_utc_ms(now_ms, pdt),
            may31_utc + 7 * MS_PER_HOUR
        );
        assert_eq!(
            local_start_of_month_utc_ms(now_ms, pdt),
            may01_utc + 7 * MS_PER_HOUR
        );

        // Today / ThisMonth で極端に古い開始時刻を渡して start_bucket_idx がクランプされた場合、
        // query_start_ms も local_bucket_start_utc_ms(start_bucket_idx) 以上に揃う
        let stale_start = now_ms - 60 * MS_PER_DAY;
        let today_spec =
            compute_period_window(UsagePeriod::Today, now_ms, jst, stale_start, stale_start);
        let today_min_bucket_start = local_bucket_start_utc_ms(
            today_spec.start_bucket_idx,
            jst,
            UsageBucketGranularity::Hourly,
        );
        assert_eq!(today_spec.query_start_ms, today_min_bucket_start);
        assert_eq!(today_spec.end_bucket_idx - today_spec.start_bucket_idx, 23);

        let month_spec = compute_period_window(
            UsagePeriod::ThisMonth,
            now_ms,
            pdt,
            stale_start,
            stale_start,
        );
        let month_min_bucket_start = local_bucket_start_utc_ms(
            month_spec.start_bucket_idx,
            pdt,
            UsageBucketGranularity::Daily,
        );
        assert_eq!(month_spec.query_start_ms, month_min_bucket_start);
        assert_eq!(month_spec.end_bucket_idx - month_spec.start_bucket_idx, 31);
    }

    #[test]
    fn provider_display_name_fallbacks_cover_preset_driver_ids() {
        let empty = HashMap::new();
        assert_eq!(format_provider_display_name("acp:codex", &empty), "Codex");
        assert_eq!(format_provider_display_name("claude-cli", &empty), "Claude");
        assert_eq!(
            format_provider_display_name("acp:agy", &empty),
            "Antigravity"
        );
        assert_eq!(format_provider_display_name("acp:gemini", &empty), "Gemini");
        assert_eq!(
            format_provider_display_name("acp:opencode", &empty),
            "OpenCode"
        );
    }

    #[test]
    fn codex_tail_readonly_skips_partial_leading_line_across_utf8_boundary_over_64kib() {
        let now_ms = 1_780_000_000_000u64;
        let future_ms = now_ms + 2 * MS_PER_HOUR;
        let tmp_dir = std::env::temp_dir().join(format!(
            "nexum-codex-tail-utf8-{}-{}",
            std::process::id(),
            unix_time_ms()
        ));
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let path = tmp_dir.join("rollout-large.jsonl");

        // 64 KiB 超のファイルを作成し、先頭シーク位置がマルチバイト UTF-8 文字の途中に当たるようにする
        let mut content = String::new();
        let jp_line = format!(
            r#"{{"type":"session_meta","note":"{}"}}"#,
            "日本語マルチバイト境界テスト".repeat(10)
        );
        while content.len() < (CODEX_TAIL_MAX_BYTES as usize) + 4096 {
            content.push_str(&jp_line);
            content.push('\n');
        }
        content.push_str(&format!(
            r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":41.5,"window_minutes":300,"resets_at":{future_ms}}}}}}}}}"#
        ));
        content.push('\n');
        std::fs::write(&path, content.as_bytes()).expect("write large rollout");

        let tail = read_file_tail_readonly(&path, CODEX_TAIL_MAX_BYTES).expect("read tail");
        // 先頭途切れ行が破棄されているため、先頭は完全な JSON 行（'{'）から始まる
        assert!(
            tail.starts_with(b"{"),
            "partial leading line must be skipped"
        );
        let parsed = parse_codex_rate_limits_from_tail(&tail, now_ms).expect("parse tail");
        let primary = parsed.primary.expect("primary");
        assert!((primary.used_percent - 41.5).abs() < 1e-6);
        // ミリ秒エポックはそのまま保持される（1000 倍されない）
        assert_eq!(primary.resets_at_ms, Some(future_ms));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn codex_rate_limit_window_handles_ms_resets_and_clamps_invalid_percentages() {
        let now_ms = 1_780_000_000_000u64;
        let future_ms = now_ms + 3 * MS_PER_HOUR;

        // >100 は 100.0 にクランプ、ミリ秒 resets_at はそのまま保持
        let over = serde_json::json!({
            "used_percent": 150.0,
            "window_minutes": 300,
            "resets_at": future_ms
        });
        let win = parse_codex_rate_limit_window(&over, now_ms).expect("clamped");
        assert!((win.used_percent - 100.0).abs() < 1e-6);
        assert_eq!(win.resets_at_ms, Some(future_ms));

        // 負数や非数値（null/文字列）は None
        let neg = serde_json::json!({
            "used_percent": -5.0,
            "resets_at": future_ms
        });
        assert!(parse_codex_rate_limit_window(&neg, now_ms).is_none());

        // used_percent_from_used_limit の NaN / 負数 / >100 クランプ
        assert_eq!(used_percent_from_used_limit(f64::NAN, 100.0), 0.0);
        assert_eq!(used_percent_from_used_limit(-10.0, 100.0), 0.0);
        assert_eq!(used_percent_from_used_limit(10.0, f64::NAN), 0.0);
        assert_eq!(used_percent_from_used_limit(180.0, 100.0), 100.0);
    }

    #[test]
    fn codex_telemetry_prefers_newer_mtime_and_scans_over_256_files_descending() {
        let now_ms = 1_780_000_000_000u64;
        let future_sec = (now_ms + 4 * MS_PER_HOUR) / 1_000;
        let tmp_root = std::env::temp_dir().join(format!(
            "nexum-codex-desc-scan-{}-{}",
            std::process::id(),
            unix_time_ms()
        ));

        // 1. 2025/01/01 に 270 件（> CODEX_MAX_SCAN_FILES = 256）の古い rollout を作成
        let old_dir = tmp_root.join("2025").join("01").join("01");
        std::fs::create_dir_all(&old_dir).expect("create old dir");
        let old_payload = format!(
            r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":11.0,"resets_at":{future_sec}}}}}}}}}"#
        );
        for i in 0..270 {
            let p = old_dir.join(format!("rollout-2025-01-01-{i:04}.jsonl"));
            std::fs::write(&p, &old_payload).expect("write old rollout");
        }

        // 2. 2026/12/16 に最新 rollout を 2 件作成し、mtime 比較も検証する
        let new_dir = tmp_root.join("2026").join("12").join("16");
        std::fs::create_dir_all(&new_dir).expect("create new dir");
        let older_new = new_dir.join("rollout-2026-12-16T01-00-00.jsonl");
        std::fs::write(
            &older_new,
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":22.0,"resets_at":{future_sec}}}}}}}}}"#
            ),
        )
        .expect("write older_new");

        // 明確に新しい mtime を付与するためわずかに待機してから最新ファイルを書き込む
        std::thread::sleep(std::time::Duration::from_millis(30));
        let newest = new_dir.join("rollout-2026-12-16T02-00-00.jsonl");
        std::fs::write(
            &newest,
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":77.0,"resets_at":{future_sec}}}}}}}}}"#
            ),
        )
        .expect("write newest");

        let telemetry =
            read_codex_local_telemetry_from_dirs(std::slice::from_ref(&tmp_root), now_ms)
                .expect("telemetry found via descending scan");
        let primary = telemetry.primary.expect("primary");
        assert!(
            (primary.used_percent - 77.0).abs() < 1e-6,
            "expected newest 2026 file (77.0%), got {}",
            primary.used_percent
        );

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn rfc3339_parser_handles_utc_offsets_and_millis() {
        let base_day = (days_from_civil(2026, 12, 17) as u64) * MS_PER_DAY;
        assert_eq!(
            parse_rfc3339_to_epoch_ms("2026-12-17T00:00:00Z"),
            Some(base_day)
        );
        assert_eq!(
            parse_rfc3339_to_epoch_ms("2026-12-17T00:00:00.25Z"),
            Some(base_day + 250)
        );
        assert_eq!(
            parse_rfc3339_to_epoch_ms("2026-12-17T09:00:00.123456+09:00"),
            Some(base_day + 123)
        );
        assert_eq!(
            parse_rfc3339_to_epoch_ms("2026-12-16T19:00:00-05:00"),
            Some(base_day)
        );
        assert_eq!(parse_rfc3339_to_epoch_ms("not-a-timestamp"), None);
        assert_eq!(parse_rfc3339_to_epoch_ms("2026-13-01T00:00:00Z"), None);
        // うるう年・月末日・ASCII 数字厳格検証
        assert_eq!(
            parse_rfc3339_to_epoch_ms("2024-02-29T00:00:00Z"),
            Some((days_from_civil(2024, 2, 29) as u64) * MS_PER_DAY)
        );
        assert_eq!(
            parse_rfc3339_to_epoch_ms("2000-02-29T00:00:00Z"),
            Some((days_from_civil(2000, 2, 29) as u64) * MS_PER_DAY)
        );
        assert_eq!(parse_rfc3339_to_epoch_ms("2026-02-29T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_to_epoch_ms("2100-02-29T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_to_epoch_ms("2026-04-31T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_to_epoch_ms("2026-+1-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_to_epoch_ms("2026-12-+1T00:00:00Z"), None);
    }

    #[test]
    fn agy_usage_json_parser_supports_multiple_shapes_and_fails_soft() {
        let now_ms = (days_from_civil(2026, 12, 17) as u64) * MS_PER_DAY;
        let future_iso = "2026-12-17T05:00:00Z";
        let future_ms = now_ms + 5 * MS_PER_HOUR;

        // 1. トップレベル配列（utilization 0..1 正規化 + RFC3339 resets_at）
        let arr_json = format!(
            r#"[{{"id":"five_hour","label":"5h Quota","utilization":0.42,"resets_at":"{future_iso}"}}]"#
        );
        let parsed = parse_agy_usage_json(&arr_json, now_ms).expect("array parsed");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].provider_id, "acp:agy");
        assert_eq!(parsed[0].measure_kind, QuotaWindowMeasureKind::ExactLimit);
        assert_eq!(
            parsed[0].source_kind,
            Some(QuotaWindowSourceKind::OfficialTelemetry)
        );
        assert!((parsed[0].used_percent.expect("used") - 42.0).abs() < 1e-6);
        assert!((parsed[0].remaining_percent.expect("rem") - 58.0).abs() < 1e-6);
        assert_eq!(parsed[0].resets_at_ms, Some(future_ms));

        // 2. quotas ラッパー（remaining_percent からの逆算）
        let quotas_json = format!(
            r#"{{"quotas":[{{"model":"gemini-3-pro","remaining_percent":75.0,"resetsAt":{future_ms}}}]}}"#
        );
        let parsed2 = parse_agy_usage_json(&quotas_json, now_ms).expect("quotas parsed");
        assert_eq!(parsed2.len(), 1);
        assert_eq!(parsed2[0].window_label, "gemini-3-pro");
        assert!((parsed2[0].used_percent.expect("used") - 25.0).abs() < 1e-6);
        assert_eq!(parsed2[0].resets_at_ms, Some(future_ms));

        // 3. 名前付きオブジェクト（five_hour / weekly）
        let named_json = format!(
            r#"{{"five_hour":{{"used_percent":18.5,"resets_at":"{future_iso}"}},"weekly":{{"used":30,"limit":100}}}}"#
        );
        let parsed3 = parse_agy_usage_json(&named_json, now_ms).expect("named parsed");
        assert_eq!(parsed3.len(), 2);
        assert!((parsed3[0].used_percent.expect("5h") - 18.5).abs() < 1e-6);
        assert!((parsed3[1].used_percent.expect("weekly") - 30.0).abs() < 1e-6);

        // 4. 未認証メッセージや空 JSON は None へフェイルソフト
        assert!(parse_agy_usage_json("Please sign in to Antigravity", now_ms).is_none());
        assert!(parse_agy_usage_json("{}", now_ms).is_none());
        assert!(parse_agy_usage_json("", now_ms).is_none());
    }

    #[test]
    fn claude_scanner_deduplicates_streaming_chunks_and_respects_tail_cap() {
        let now_ms = unix_time_ms();
        let tmp_root = std::env::temp_dir().join(format!(
            "nexum-claude-scan-test-{}-{}",
            std::process::id(),
            now_ms
        ));
        let proj_dir = tmp_root.join("project-a");
        std::fs::create_dir_all(&proj_dir).expect("create project dir");
        let file_path = proj_dir.join("session-1.jsonl");

        // 同一 message.id のストリーミング中間チャンク 3 件（最大値のみ 1 回計上されるべき）
        let lines = [
            r#"{"type":"user","sessionId":"ext-s1","timestamp":"2026-12-17T10:00:00Z","message":{"role":"user","content":"hi"}}"#,
            r#"{"type":"assistant","sessionId":"ext-s1","timestamp":"2026-12-17T10:00:01Z","message":{"id":"msg_1","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":10,"cache_read_input_tokens":500,"cache_creation_input_tokens":50}}}"#,
            r#"{"type":"assistant","sessionId":"ext-s1","timestamp":"2026-12-17T10:00:02Z","message":{"id":"msg_1","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":80,"cache_read_input_tokens":500,"cache_creation_input_tokens":50}}}"#,
            r#"{"type":"assistant","sessionId":"ext-s1","timestamp":"2026-12-17T10:00:03Z","message":{"id":"msg_1","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"output_tokens":200,"cache_read_input_tokens":500,"cache_creation_input_tokens":50}}}"#,
        ];
        std::fs::write(&file_path, lines.join("\n")).expect("write claude jsonl");

        let events = scan_claude_projects_dirs(std::slice::from_ref(&tmp_root), 0);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].driver_id, "claude-cli");
        assert_eq!(events[0].session_id, "ext-s1");
        assert_eq!(events[0].model_id, "claude-sonnet-4-5");
        assert_eq!(events[0].input_tokens, 100);
        assert_eq!(events[0].output_tokens, 200);
        assert_eq!(events[0].cached_input_tokens, 500);
        assert_eq!(events[0].cache_creation_input_tokens, 50);

        // 大容量ファイルで末尾上限（1 KiB）を超過しても先頭途切れ行を捨てて末尾イベントを安全に抽出する
        let big_path = proj_dir.join("session-big.jsonl");
        let mut big = String::new();
        for i in 0..40 {
            big.push_str(&format!(
                r#"{{"type":"assistant","sessionId":"ext-big","timestamp":"2026-12-17T10:00:00Z","message":{{"id":"old_{i}","model":"claude-sonnet-4-5","usage":{{"input_tokens":10,"output_tokens":5}}}}}}"#
            ));
            big.push('\n');
        }
        big.push_str(r#"{"type":"assistant","sessionId":"ext-big","timestamp":"2026-12-17T10:05:00Z","message":{"id":"tail_msg","model":"claude-sonnet-4-5","usage":{"input_tokens":777,"output_tokens":333}}}"#);
        big.push('\n');
        std::fs::write(&big_path, big.as_bytes()).expect("write big claude jsonl");

        let tail_events = scan_claude_projects_dirs_with_limits(
            std::slice::from_ref(&tmp_root),
            0,
            MAX_FILES_PER_PROVIDER,
            1024,
            MAX_TOTAL_BYTES_PER_PROVIDER,
        );
        assert!(
            tail_events.iter().any(|e| e.session_id == "ext-big"
                && e.input_tokens == 777
                && e.output_tokens == 333)
        );

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn codex_scanner_handles_total_tokens_only_and_unavailable_driver_visibility() {
        let now_ms = (days_from_civil(2026, 12, 17) as u64) * MS_PER_DAY + 12 * MS_PER_HOUR;
        let future_sec = (now_ms + 3 * MS_PER_HOUR) / 1_000;
        let tmp_root = std::env::temp_dir().join(format!(
            "nexum-codex-tokens-test-{}-{}",
            std::process::id(),
            unix_time_ms()
        ));
        let day_dir = tmp_root.join("2026").join("12").join("17");
        std::fs::create_dir_all(&day_dir).expect("create day dir");
        let rollout_path = day_dir.join("rollout-2026-12-17T10-00-00.jsonl");

        // Codex v0.174+ の total_tokens のみ非ゼロ行 + 重複スナップショット + 増分行
        let lines = [
            r#"{"type":"session_meta","payload":{"id":"codex-ext-1","model":"gpt-5.4"}}"#
                .to_owned(),
            format!(
                r#"{{"type":"event_msg","timestamp":"2026-12-17T10:00:00Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":51390}}}},"rate_limits":{{"primary":{{"used_percent":14.0,"resets_at":{future_sec}}}}}}}}}"#
            ),
            // 同一 total_tokens の重複通知（二重計上されてはならない）
            r#"{"type":"event_msg","timestamp":"2026-12-17T10:01:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":51390}}}}"#.to_owned(),
            // 次ターンの増分（+10,000）
            r#"{"type":"event_msg","timestamp":"2026-12-17T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":61390}}}}"#.to_owned(),
        ];
        std::fs::write(&rollout_path, lines.join("\n")).expect("write codex rollout");

        let (events, telemetry) =
            scan_codex_sessions_dirs(std::slice::from_ref(&tmp_root), 0, now_ms);
        assert_eq!(events.len(), 2);
        let total_in: u64 = events.iter().map(|e| e.input_tokens).sum();
        assert_eq!(total_in, 61_390);
        assert_eq!(events[0].model_id, "gpt-5.4");
        assert!(telemetry.and_then(|t| t.primary).is_some());

        // codex-acp が unavailable でもテレメトリまたは実トークンがあれば quota_windows に表示される
        let drivers = vec![make_cli_driver("acp:codex", "Codex", false)];
        let display_map = HashMap::new();
        let mut rolling_5h = Vec::new();
        let mut rolling_7d = Vec::new();
        let event_refs: Vec<&ExternalUsageEvent> = events.iter().collect();
        merge_external_events_into_rolling(
            &mut rolling_5h,
            &event_refs,
            now_ms.saturating_sub(ROLLING_5H_MS),
            now_ms,
        );
        merge_external_events_into_rolling(
            &mut rolling_7d,
            &event_refs,
            now_ms.saturating_sub(ROLLING_7D_MS),
            now_ms,
        );

        let windows = build_quota_windows(
            now_ms,
            None,
            &drivers,
            &display_map,
            &rolling_5h,
            &rolling_7d,
            None,
            telemetry.as_ref(),
            None,
        );
        let codex_5h = windows
            .iter()
            .find(|w| w.provider_id == "acp:codex" && w.window_id == "5h")
            .expect("codex 5h visible even when driver unavailable");
        assert_eq!(codex_5h.used_value, 61_390);
        assert_eq!(codex_5h.measure_kind, QuotaWindowMeasureKind::ExactLimit);
        assert!((codex_5h.used_percent.expect("pct") - 14.0).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn codex_mid_file_tail_seek_extracts_trailing_uuid_from_rollout_filename() {
        let now_ms = (days_from_civil(2026, 12, 17) as u64) * MS_PER_DAY + 12 * MS_PER_HOUR;
        let uuid = "0194f123-4567-789a-bcde-f0123456789a";
        let tmp_root = std::env::temp_dir().join(format!(
            "nexum-codex-uuid-tail-{}-{}",
            std::process::id(),
            unix_time_ms()
        ));
        let day_dir = tmp_root.join("2026").join("12").join("17");
        std::fs::create_dir_all(&day_dir).expect("create day dir");
        let rollout_path = day_dir.join(format!("rollout-2026-12-17T12-00-00-{uuid}.jsonl"));

        // 先頭に session_meta と大量のパディングを置き、途中シークで session_meta が飛ばされる状況を再現
        let mut content = String::new();
        content.push_str(&format!(
            r#"{{"type":"session_meta","payload":{{"id":"{uuid}","model":"gpt-5.4"}}}}"#
        ));
        content.push('\n');
        for i in 0..40 {
            content.push_str(&format!(
                r#"{{"type":"response_item","payload":{{"index":{i},"text":"{}"}}}}"#,
                "padding-data-".repeat(8)
            ));
            content.push('\n');
        }
        content.push_str(
            r#"{"type":"event_msg","timestamp":"2026-12-17T11:30:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":5000,"output_tokens":1000},"last_token_usage":{"input_tokens":500,"output_tokens":100}}}}"#,
        );
        content.push('\n');
        std::fs::write(&rollout_path, content.as_bytes()).expect("write rollout");

        let (events, _) = scan_codex_sessions_dirs_with_limits(
            std::slice::from_ref(&tmp_root),
            0,
            now_ms,
            MAX_FILES_PER_PROVIDER,
            1024,
            MAX_TOTAL_BYTES_PER_PROVIDER,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].session_id, uuid);
        assert_eq!(events[0].input_tokens, 500);
        assert_eq!(events[0].output_tokens, 100);

        // フォールバック抽出の境界ケース
        assert_eq!(
            extract_codex_fallback_session_id(Path::new(
                "rollout-2026-12-17T12-00-00-0194f123-4567-789a-bcde-f0123456789a.jsonl"
            )),
            uuid
        );
        assert_eq!(
            extract_codex_fallback_session_id(Path::new("rollout-2026-12-17T12-00-00.jsonl")),
            "rollout-2026-12-17T12-00-00"
        );

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn stream_jsonl_skips_oversized_line_without_stalling() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "nexum-stream-cap-test-{}-{}",
            std::process::id(),
            unix_time_ms()
        ));
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let path = tmp_dir.join("mixed.jsonl");

        let oversized = format!(r#"{{"big":"{}"}}"#, "A".repeat(2048));
        let normal = r#"{"ok":true}"#;
        std::fs::write(&path, format!("{oversized}\n{normal}\n")).expect("write mixed jsonl");

        let mut remaining = 1024 * 1024u64;
        let mut seen = Vec::new();
        stream_jsonl_lines_bounded_with_line_cap(
            &path,
            1024 * 1024,
            256,
            &mut remaining,
            |_, _, l| {
                seen.push(l.to_owned());
            },
        );
        assert_eq!(seen, vec![normal.to_owned()]);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn claude_fallback_dedup_key_is_file_scoped_for_shared_session_id() {
        let tmp_root = std::env::temp_dir().join(format!(
            "nexum-claude-filescope-test-{}-{}",
            std::process::id(),
            unix_time_ms()
        ));
        let proj_dir = tmp_root.join("project-sub");
        std::fs::create_dir_all(&proj_dir).expect("create project dir");

        // message.id / requestId が無く同一 sessionId を共有する 2 ファイル（親 + サブエージェント想定）
        let line_a = r#"{"type":"assistant","sessionId":"shared-sess","timestamp":"2026-12-17T10:00:00Z","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":111,"output_tokens":22}}}"#;
        let line_b = r#"{"type":"assistant","sessionId":"shared-sess","timestamp":"2026-12-17T10:01:00Z","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":333,"output_tokens":44}}}"#;
        std::fs::write(proj_dir.join("parent.jsonl"), format!("{line_a}\n")).expect("write a");
        std::fs::write(proj_dir.join("subagent.jsonl"), format!("{line_b}\n")).expect("write b");

        let events = scan_claude_projects_dirs(std::slice::from_ref(&tmp_root), 0);
        assert_eq!(events.len(), 2);
        let total_in: u64 = events.iter().map(|e| e.input_tokens).sum();
        assert_eq!(total_in, 444);

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn quota_windows_never_fabricate_resets_at_and_apply_agy_display_map_and_dedup() {
        let now_ms = (days_from_civil(2026, 12, 17) as u64) * MS_PER_DAY + 12 * MS_PER_HOUR;
        let future_iso = "2026-12-17T17:00:00Z";

        // 1. oldest_event_at_ms が None の場合は processed > 0 でも resets_at_ms を捏造しない
        let drivers = vec![make_cli_driver("claude-cli", "Claude", true)];
        let rolling_row = RollingDriverUsageRow {
            driver_id: "claude-cli".to_owned(),
            session_count: 1,
            event_count: 1,
            turn_count: 1,
            input_tokens: 500,
            output_tokens: 100,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            reported_cost_microdollars: 0,
            oldest_event_at_ms: None,
        };
        let mut display_map = HashMap::new();
        display_map.insert("acp:agy".to_owned(), "Custom Fork Agy".to_owned());

        // 2. parse_agy_usage_json は最初の非空配列キーで停止し、重複 window_id も排除する
        let dup_json = format!(
            r#"{{"windows":[{{"id":"five_hour","used_percent":20.0,"resets_at":"{future_iso}"}},{{"id":"five_hour","used_percent":99.0}}],"quotas":[{{"id":"extra","used_percent":50.0}}]}}"#
        );
        let agy_windows = parse_agy_usage_json(&dup_json, now_ms).expect("agy parsed");
        assert_eq!(agy_windows.len(), 1);
        assert_eq!(agy_windows[0].window_id, "five_hour");
        assert!((agy_windows[0].used_percent.expect("pct") - 20.0).abs() < 1e-6);

        let windows = build_quota_windows(
            now_ms,
            None,
            &drivers,
            &display_map,
            std::slice::from_ref(&rolling_row),
            std::slice::from_ref(&rolling_row),
            None,
            None,
            Some(&agy_windows),
        );

        let agy_win = windows
            .iter()
            .find(|w| w.provider_id == "acp:agy" && w.window_id == "five_hour")
            .expect("agy window");
        assert_eq!(agy_win.provider_display_name, "Custom Fork Agy");

        let claude_5h = windows
            .iter()
            .find(|w| w.provider_id == "claude-cli" && w.window_id == "5h")
            .expect("claude 5h");
        assert_eq!(claude_5h.used_value, 600);
        assert_eq!(claude_5h.resets_at_ms, None);

        let claude_7d = windows
            .iter()
            .find(|w| w.provider_id == "claude-cli" && w.window_id == "weekly")
            .expect("claude weekly");
        assert_eq!(claude_7d.used_value, 600);
        assert_eq!(claude_7d.resets_at_ms, None);
    }

    #[test]
    fn parse_claude_oauth_usage_json_prefers_precise_preserves_null_reset_and_falls_back_to_limits()
    {
        let now_ms = parse_rfc3339_to_epoch_ms("2026-12-18T08:00:00Z").expect("now");
        let live_json = r#"{
            "five_hour": { "utilization": 9.0, "utilization_precise": 8.8, "resets_at": "2026-12-18T10:20:00+00:00" },
            "seven_day": { "utilization": 42.0, "utilization_precise": 41.9, "resets_at": "2026-12-19T12:00:00+00:00" },
            "limits": [
                { "kind": "session", "percent": 99, "resets_at": "2026-12-18T10:20:00+00:00" },
                { "kind": "weekly_all", "percent": 99, "resets_at": "2026-12-19T12:00:00+00:00" }
            ]
        }"#;
        let parsed = parse_claude_oauth_usage_json(live_json, now_ms).expect("parsed");
        let p = parsed.primary.expect("primary");
        let s = parsed.secondary.expect("secondary");
        assert!((p.used_percent - 8.8).abs() < 1e-6);
        assert_eq!(p.window_minutes, Some(300));
        assert_eq!(
            p.resets_at_ms,
            parse_rfc3339_to_epoch_ms("2026-12-18T10:20:00+00:00")
        );
        assert!((s.used_percent - 41.9).abs() < 1e-6);
        assert_eq!(s.window_minutes, Some(10_080));
        assert_eq!(
            s.resets_at_ms,
            parse_rfc3339_to_epoch_ms("2026-12-19T12:00:00+00:00")
        );

        // resets_at が null の 0% 新規枠も破棄しない
        let fresh_json = r#"{
            "five_hour": { "utilization": 0.0, "resets_at": null },
            "seven_day": { "utilization": 12.5, "resets_at": null }
        }"#;
        let fresh = parse_claude_oauth_usage_json(fresh_json, now_ms).expect("fresh");
        assert!((fresh.primary.expect("p").used_percent - 0.0).abs() < 1e-6);
        assert_eq!(fresh.primary.expect("p").resets_at_ms, None);
        assert!((fresh.secondary.expect("s").used_percent - 12.5).abs() < 1e-6);
        assert_eq!(fresh.secondary.expect("s").resets_at_ms, None);

        // five_hour / seven_day 欠損時は limits 配列へフォールバックする
        let limits_only = r#"{
            "limits": [
                { "kind": "session", "percent": 15, "percent_precise": 14.7, "resets_at": "2026-12-18T11:00:00Z" },
                { "kind": "weekly_all", "percent": 55, "resets_at": null }
            ]
        }"#;
        let fallback = parse_claude_oauth_usage_json(limits_only, now_ms).expect("limits");
        assert!((fallback.primary.expect("p").used_percent - 14.7).abs() < 1e-6);
        assert!((fallback.secondary.expect("s").used_percent - 55.0).abs() < 1e-6);
        assert_eq!(fallback.secondary.expect("s").resets_at_ms, None);
    }

    #[test]
    fn parse_codex_wham_usage_json_parses_windows_and_reset_fallback() {
        let now_ms = 1_797_570_000_000u64;
        let live_json = r#"{
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": { "used_percent": 0, "limit_window_seconds": 18000, "reset_after_seconds": 16213, "reset_at": 1797589166 },
                "secondary_window": { "used_percent": 1.5, "limit_window_seconds": 604800, "reset_after_seconds": 477328 }
            }
        }"#;
        let parsed = parse_codex_wham_usage_json(live_json, now_ms).expect("wham");
        let p = parsed.primary.expect("primary");
        let s = parsed.secondary.expect("secondary");
        assert!((p.used_percent - 0.0).abs() < 1e-6);
        assert_eq!(p.window_minutes, Some(300));
        assert_eq!(p.resets_at_ms, Some(1_797_589_166_000));
        assert!((s.used_percent - 1.5).abs() < 1e-6);
        assert_eq!(s.window_minutes, Some(10_080));
        assert_eq!(s.resets_at_ms, Some(now_ms + 477_328 * 1_000));

        // reset_at / reset_after_seconds 共に無くても 0% 新規枠を保持する
        let minimal = r#"{
            "rate_limit": {
                "primary_window": { "used_percent": 0, "limit_window_seconds": 18000 }
            }
        }"#;
        let min_parsed = parse_codex_wham_usage_json(minimal, now_ms).expect("minimal");
        assert_eq!(min_parsed.primary.expect("p").resets_at_ms, None);
        assert_eq!(min_parsed.secondary, None);
    }

    #[test]
    fn merge_plan_quota_telemetry_prefers_live_and_fills_missing_from_local() {
        let live = PlanQuotaTelemetry {
            primary: Some(PlanQuotaWindow {
                used_percent: 12.0,
                window_minutes: Some(300),
                resets_at_ms: Some(2_000_000),
            }),
            secondary: None,
        };
        let local = PlanQuotaTelemetry {
            primary: Some(PlanQuotaWindow {
                used_percent: 8.0,
                window_minutes: Some(300),
                resets_at_ms: Some(1_500_000),
            }),
            secondary: Some(PlanQuotaWindow {
                used_percent: 33.0,
                window_minutes: Some(10_080),
                resets_at_ms: Some(5_000_000),
            }),
        };
        let merged = merge_plan_quota_telemetry(Some(live), Some(local)).expect("merged");
        assert!((merged.primary.expect("p").used_percent - 12.0).abs() < 1e-6);
        assert!((merged.secondary.expect("s").used_percent - 33.0).abs() < 1e-6);
    }

    #[test]
    fn oauth_credential_parsers_validate_expiry_and_reject_oversize() {
        let now_ms = 1_800_000_000_000u64;
        let valid_claude = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"  tok-valid  ","expiresAt":{}}}}}"#,
            now_ms + 60_000
        );
        let parsed = parse_claude_credentials_json(valid_claude.as_bytes(), now_ms).expect("valid");
        assert_eq!(parsed.access_token, "tok-valid");

        // 期限切れトークンはスキップする
        let expired_claude = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"tok-expired","expiresAt":{}}}}}"#,
            now_ms
        );
        assert!(parse_claude_credentials_json(expired_claude.as_bytes(), now_ms).is_none());

        // Codex auth.json
        let valid_codex = br#"{"tokens":{"access_token":"codex-tok","account_id":"acct-123"}}"#;
        let codex_cred = parse_codex_auth_json(valid_codex).expect("codex");
        assert_eq!(codex_cred.access_token, "codex-tok");
        assert_eq!(codex_cred.account_id.as_deref(), Some("acct-123"));

        // 64 KiB 超過ファイルは拒否される
        let tmp_dir = tempfile::tempdir().expect("tempdir");
        let big_path = tmp_dir.path().join(".credentials.json");
        let big_data = vec![b' '; OAUTH_CREDENTIAL_MAX_BYTES + 1];
        std::fs::write(&big_path, &big_data).expect("write");
        assert!(read_small_file_readonly(&big_path, OAUTH_CREDENTIAL_MAX_BYTES).is_none());
    }

    #[test]
    fn oauth_quota_cache_enforces_ttl_429_clamping_eviction_and_token_hashing() {
        assert_eq!(parse_retry_after_ms(None), 300_000);
        assert_eq!(parse_retry_after_ms(Some("invalid")), 300_000);
        assert_eq!(parse_retry_after_ms(Some("10")), 60_000);
        assert_eq!(parse_retry_after_ms(Some("180")), 180_000);
        assert_eq!(parse_retry_after_ms(Some("9999")), 600_000);

        let raw_secret = "sk-ant-oat-secret-sample";
        let hashed = hash_token_for_cache(raw_secret);
        assert_eq!(hashed.len(), 64);
        assert!(!hashed.contains(raw_secret));

        let mut cache = OAuthQuotaCache::new(2);
        let k1 = OAuthQuotaCacheKey {
            provider: "claude",
            home_override: String::new(),
            token_sha256: hash_token_for_cache("t1"),
        };
        let k2 = OAuthQuotaCacheKey {
            provider: "claude",
            home_override: String::new(),
            token_sha256: hash_token_for_cache("t2"),
        };
        let k3 = OAuthQuotaCacheKey {
            provider: "codex",
            home_override: String::new(),
            token_sha256: hash_token_for_cache("t3"),
        };
        let sample = PlanQuotaTelemetry {
            primary: Some(PlanQuotaWindow {
                used_percent: 25.0,
                window_minutes: Some(300),
                resets_at_ms: None,
            }),
            secondary: None,
        };

        cache.insert(k1.clone(), Some(sample), 1_000, OAUTH_QUOTA_CACHE_TTL_OK_MS);
        assert_eq!(cache.get(&k1, 1_000 + 119_999), Some(Some(sample)));
        assert_eq!(cache.get(&k1, 1_000 + 120_000), None);

        cache.insert(k2.clone(), None, 2_000, OAUTH_QUOTA_CACHE_TTL_ERR_MS);
        assert_eq!(cache.get(&k2, 2_000 + 59_999), Some(None));
        assert_eq!(cache.get(&k2, 2_000 + 60_000), None);

        // 上限 2 件で k3 を挿入すると最古の k1 が追い出される
        cache.insert(k3.clone(), Some(sample), 3_000, OAUTH_QUOTA_CACHE_TTL_OK_MS);
        assert_eq!(cache.get(&k1, 3_000), None);
        assert_eq!(cache.get(&k2, 3_000), Some(None));
        assert_eq!(cache.get(&k3, 3_000), Some(Some(sample)));
    }

    #[test]
    fn build_quota_windows_emits_claude_official_telemetry_and_guards_remote_probes() {
        assert!(!remote_quota_probe_allowed());
        assert_eq!(CODEX_TAIL_MAX_BYTES, 256 * 1024);
        assert!(is_claude_driver_id("claude-cli"));
        assert!(is_claude_driver_id("claude"));
        assert!(!is_claude_driver_id(BUILTIN_HARNESS_DRIVER_ID));

        let now_ms = 1_800_000_000_000u64;
        let claude_tel = PlanQuotaTelemetry {
            primary: Some(PlanQuotaWindow {
                used_percent: 8.8,
                window_minutes: Some(300),
                resets_at_ms: Some(now_ms + 3_600_000),
            }),
            secondary: Some(PlanQuotaWindow {
                used_percent: 41.9,
                window_minutes: Some(10_080),
                resets_at_ms: Some(now_ms + 86_400_000),
            }),
        };
        let display_map = HashMap::new();
        // cli_driver_ids に未登録でも claude_telemetry があれば claude-cli を補完する
        let windows = build_quota_windows(
            now_ms,
            None,
            &[],
            &display_map,
            &[],
            &[],
            Some(&claude_tel),
            None,
            None,
        );
        let w5h = windows
            .iter()
            .find(|w| w.provider_id == "claude-cli" && w.window_id == "5h")
            .expect("claude 5h");
        assert_eq!(w5h.measure_kind, QuotaWindowMeasureKind::ExactLimit);
        assert_eq!(
            w5h.source_kind,
            Some(QuotaWindowSourceKind::OfficialTelemetry)
        );
        assert!((w5h.used_percent.expect("used") - 8.8).abs() < 1e-6);
        assert!((w5h.remaining_percent.expect("rem") - 91.2).abs() < 1e-6);
        assert_eq!(w5h.resets_at_ms, Some(now_ms + 3_600_000));

        let w7d = windows
            .iter()
            .find(|w| w.provider_id == "claude-cli" && w.window_id == "weekly")
            .expect("claude weekly");
        assert_eq!(w7d.measure_kind, QuotaWindowMeasureKind::ExactLimit);
        assert!((w7d.used_percent.expect("used") - 41.9).abs() < 1e-6);
        assert!((w7d.remaining_percent.expect("rem") - 58.1).abs() < 1e-6);

        // 未使用 0% かつ公式 resets_at=None の枠には古いローカル rolling リセット時刻を混ぜない
        let fresh_zero = PlanQuotaTelemetry {
            primary: Some(PlanQuotaWindow {
                used_percent: 0.0,
                window_minutes: Some(300),
                resets_at_ms: None,
            }),
            secondary: None,
        };
        let rolling_old = vec![RollingDriverUsageRow {
            driver_id: "claude-cli".to_owned(),
            session_count: 1,
            event_count: 1,
            turn_count: 1,
            input_tokens: 1_000,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            output_tokens: 100,
            reported_cost_microdollars: 0,
            oldest_event_at_ms: Some(now_ms - 60_000),
        }];
        let zero_windows = build_quota_windows(
            now_ms,
            None,
            &[],
            &display_map,
            &rolling_old,
            &rolling_old,
            Some(&fresh_zero),
            None,
            None,
        );
        let z5h = zero_windows
            .iter()
            .find(|w| w.provider_id == "claude-cli" && w.window_id == "5h")
            .expect("fresh zero 5h");
        assert_eq!(z5h.used_percent, Some(0.0));
        assert_eq!(z5h.resets_at_ms, None);

        // DaemonOptions 既定はテスト安全（リモート使用量プローブ無効）
        assert!(!crate::DaemonOptions::default().allow_remote_usage_probe);
    }

    #[test]
    fn oauth_credential_parsers_reject_invalid_headers_and_support_rfc3339_expiry() {
        let now_ms = 1_797_600_000_000u64;
        // 不正な制御文字を含む accessToken は拒否
        assert!(
            parse_claude_credentials_json(
                br#"{"claudeAiOauth":{"accessToken":"tok\r\nX-Injected: 1"}}"#,
                now_ms
            )
            .is_none()
        );
        // RFC3339 期限切れの expiresAt も正しく拒否
        assert!(
            parse_claude_credentials_json(
                br#"{"claudeAiOauth":{"accessToken":"tok-valid","expiresAt":"2020-01-01T00:00:00Z"}}"#,
                now_ms
            )
            .is_none()
        );
        // Codex: 不正な account_id はリクエスト全体を壊さず省略する
        let codex = parse_codex_auth_json(
            br#"{"tokens":{"access_token":"tok-valid","account_id":"bad\nid"}}"#,
        )
        .expect("valid token with bad account_id omitted");
        assert_eq!(codex.account_id, None);
        // Codex: 過去の reset_at は無視して正の reset_after_seconds へフォールバックする
        let past_sec = (now_ms / 1_000) - 60;
        let wham = parse_codex_wham_usage_json(
            &format!(
                r#"{{"rate_limit":{{"primary_window":{{"used_percent":12,"limit_window_seconds":18000,"reset_at":{past_sec},"reset_after_seconds":900}}}}}}"#
            ),
            now_ms,
        )
        .expect("fallback reset_after_seconds");
        assert_eq!(
            wham.primary.expect("primary").resets_at_ms,
            Some(now_ms + 900_000)
        );
    }

    #[tokio::test]
    async fn oauth_http_fetchers_enforce_headers_no_redirect_429_and_body_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn spawn_once_server(
            response_bytes: Vec<u8>,
        ) -> (String, tokio::task::JoinHandle<String>) {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback");
            let addr = listener.local_addr().expect("local addr");
            let handle = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut req_buf = vec![0u8; 4096];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let _ = sock.write_all(&response_bytes).await;
                let _ = sock.shutdown().await;
                String::from_utf8_lossy(&req_buf[..n]).into_owned()
            });
            (format!("http://127.0.0.1:{}/usage", addr.port()), handle)
        }

        let now_ms = 1_797_000_000_000u64;

        // 1. Claude 200 OK: 必須ヘッダー検証 + JSON 解析
        let claude_body = r#"{"five_hour":{"utilization_precise":11.5,"resets_at":"2026-12-20T10:00:00Z"},"seven_day":{"utilization":30.0,"resets_at":"2026-12-25T10:00:00Z"}}"#;
        let (url, req_task) = spawn_once_server(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                claude_body.len(),
                claude_body
            )
            .into_bytes(),
        )
        .await;
        match fetch_claude_oauth_quota_from_url(&url, "test-claude-tok", now_ms).await {
            OAuthFetchOutcome::Ok(t) => {
                assert!((t.primary.expect("p").used_percent - 11.5).abs() < 1e-6);
                assert!((t.secondary.expect("s").used_percent - 30.0).abs() < 1e-6);
            }
            _ => panic!("expected Ok"),
        }
        let req_raw = req_task.await.expect("req text").to_ascii_lowercase();
        assert!(req_raw.contains("authorization: bearer test-claude-tok"));
        assert!(req_raw.contains("anthropic-beta: oauth-2025-04-20"));

        // 2. Codex 200 OK: ChatGPT-Account-Id ヘッダー検証
        let codex_body = r#"{"rate_limit":{"primary_window":{"used_percent":4,"limit_window_seconds":18000,"reset_after_seconds":600}}}"#;
        let (url, req_task) = spawn_once_server(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                codex_body.len(),
                codex_body
            )
            .into_bytes(),
        )
        .await;
        let codex_cred = CodexOAuthCredential {
            access_token: "test-codex-tok".to_owned(),
            account_id: Some("acct-123".to_owned()),
        };
        match fetch_codex_wham_quota_from_url(&url, &codex_cred, now_ms).await {
            OAuthFetchOutcome::Ok(t) => {
                assert!((t.primary.expect("p").used_percent - 4.0).abs() < 1e-6);
            }
            _ => panic!("expected Ok"),
        }
        let req_raw = req_task.await.expect("req text").to_ascii_lowercase();
        assert!(req_raw.contains("authorization: bearer test-codex-tok"));
        assert!(req_raw.contains("chatgpt-account-id: acct-123"));

        // 3. 302 リダイレクト拒否（トークン漏洩防止）
        let (url, _req_task) = spawn_once_server(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        )
        .await;
        assert!(matches!(
            fetch_claude_oauth_quota_from_url(&url, "tok", now_ms).await,
            OAuthFetchOutcome::Failed
        ));

        // 4. 429 Too Many Requests + Retry-After
        let (url, _req_task) = spawn_once_server(
            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 180\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        )
        .await;
        assert!(matches!(
            fetch_claude_oauth_quota_from_url(&url, "tok", now_ms).await,
            OAuthFetchOutcome::RateLimited {
                retry_after_ms: 180_000
            }
        ));

        // 5. 64 KiB 超過レスポンス拒否
        let oversized = "x".repeat(OAUTH_RESPONSE_MAX_BYTES + 128);
        let (url, _req_task) = spawn_once_server(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                oversized.len(),
                oversized
            )
            .into_bytes(),
        )
        .await;
        assert!(matches!(
            fetch_claude_oauth_quota_from_url(&url, "tok", now_ms).await,
            OAuthFetchOutcome::Failed
        ));
    }

    #[test]
    fn agy_usage_json_parser_handles_grouped_buckets_snake_case_wrappers_and_noisy_stdout() {
        let now_ms = (days_from_civil(2026, 12, 18) as u64) * MS_PER_DAY + 15 * MS_PER_HOUR;
        let gemini_5h_reset_ms =
            (days_from_civil(2026, 12, 18) as u64) * MS_PER_DAY + 20 * MS_PER_HOUR + 30 * 60_000;
        let gemini_weekly_reset_ms =
            (days_from_civil(2026, 12, 24) as u64) * MS_PER_DAY + 12 * MS_PER_HOUR;

        // 1. 公式 groups[].buckets[] スキーマ（2 グループ × 2 ウィンドウ = 4 枠）
        let grouped_json = r#"{
          "groups": [
            {
              "displayName": "Gemini Models",
              "description": "Primary group",
              "buckets": [
                {
                  "bucketId": "gemini-weekly",
                  "displayName": "Weekly Limit",
                  "window": "weekly",
                  "resetTime": "2026-12-24T12:00:00Z",
                  "remainingFraction": 0.56
                },
                {
                  "bucketId": "gemini-5h",
                  "displayName": "Five Hour Limit",
                  "window": "5h",
                  "resetTime": "2026-12-18T20:30:00Z",
                  "remainingFraction": 0.99
                }
              ]
            },
            {
              "displayName": "Claude and GPT models",
              "buckets": [
                {
                  "bucketId": "3p-5h",
                  "displayName": "Five Hour Limit",
                  "window": "5h",
                  "resetTime": "1970-01-01T00:00:00Z",
                  "remainingFraction": 1.0
                },
                {
                  "bucketId": "3p-weekly",
                  "displayName": "Weekly Limit",
                  "window": "weekly",
                  "resetTime": "1970-01-01T00:00:00Z",
                  "remainingFraction": 1.0
                }
              ]
            }
          ]
        }"#;

        let parsed = parse_agy_usage_json(grouped_json, now_ms).expect("grouped buckets parsed");
        assert_eq!(parsed.len(), 4);

        // 5h 枠が週間枠より先に来る決定的な並び順
        let ids: Vec<&str> = parsed.iter().map(|w| w.window_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["gemini-5h", "3p-5h", "gemini-weekly", "3p-weekly"]
        );

        let labels: Vec<&str> = parsed.iter().map(|w| w.window_label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Gemini Models · 5h",
                "Claude and GPT models · 5h",
                "Gemini Models · Weekly",
                "Claude and GPT models · Weekly",
            ]
        );

        assert_eq!(parsed[0].measure_kind, QuotaWindowMeasureKind::ExactLimit);
        assert_eq!(
            parsed[0].source_kind,
            Some(QuotaWindowSourceKind::OfficialTelemetry)
        );
        assert_eq!(parsed[0].value_unit, "percent");
        assert_eq!(parsed[0].limit_value, Some(100));
        assert!((parsed[0].remaining_percent.expect("rem") - 99.0).abs() < 1e-6);
        assert!((parsed[0].used_percent.expect("used") - 1.0).abs() < 1e-6);
        assert_eq!(parsed[0].resets_at_ms, Some(gemini_5h_reset_ms));

        // 1970-01-01T00:00:00Z のプレースホルダ時刻は None へ正規化される
        assert!((parsed[1].remaining_percent.expect("rem") - 100.0).abs() < 1e-6);
        assert!((parsed[1].used_percent.expect("used") - 0.0).abs() < 1e-6);
        assert_eq!(parsed[1].resets_at_ms, None);

        assert!((parsed[2].remaining_percent.expect("rem") - 56.0).abs() < 1e-6);
        assert!((parsed[2].used_percent.expect("used") - 44.0).abs() < 1e-6);
        assert_eq!(parsed[2].resets_at_ms, Some(gemini_weekly_reset_ms));

        assert!((parsed[3].remaining_percent.expect("rem") - 100.0).abs() < 1e-6);
        assert!((parsed[3].used_percent.expect("used") - 0.0).abs() < 1e-6);
        assert_eq!(parsed[3].resets_at_ms, None);

        // build_quota_windows は driver_display_map の表示名（AGY (ACP) 等）を適用する
        let mut display_map = HashMap::new();
        display_map.insert("acp:agy".to_owned(), "AGY (ACP)".to_owned());
        let built = build_quota_windows(
            now_ms,
            None,
            &[],
            &display_map,
            &[],
            &[],
            None,
            None,
            Some(&parsed),
        );
        assert_eq!(built.len(), 4);
        assert!(built.iter().all(|w| w.provider_display_name == "AGY (ACP)"));

        // 2. snake_case + groups[].windows[] + quotaSummary ラッパー + bucket_id 省略時のフォールバック ID
        let snake_json = r#"{
          "quotaSummary": {
            "groups": [
              {
                "group_name": "Model Group A",
                "windows": [
                  {
                    "display_name": "Weekly Limit",
                    "window": "seven_day",
                    "reset_time": "2026-12-24T12:00:00Z",
                    "remaining_fraction": 0.75
                  },
                  {
                    "display_name": "Five Hour Limit",
                    "window": "five_hour",
                    "reset_time": "2026-12-18T20:30:00Z",
                    "remaining_fraction": 0.9
                  }
                ]
              },
              {
                "display_name": "Model Group B",
                "windows": [
                  {
                    "bucket_id": "group-b-daily",
                    "window": "24h",
                    "remaining_fraction": 0.5
                  }
                ]
              }
            ]
          }
        }"#;
        let parsed_snake = parse_agy_usage_json(snake_json, now_ms).expect("snake parsed");
        assert_eq!(parsed_snake.len(), 3);
        assert_eq!(parsed_snake[0].window_id, "model-group-a:five_hour");
        assert_eq!(parsed_snake[0].window_label, "Model Group A · 5h");
        assert!((parsed_snake[0].used_percent.expect("used") - 10.0).abs() < 1e-6);
        assert_eq!(parsed_snake[1].window_id, "group-b-daily");
        assert_eq!(parsed_snake[1].window_label, "Model Group B · 24h");
        assert!((parsed_snake[1].used_percent.expect("used") - 50.0).abs() < 1e-6);
        assert_eq!(parsed_snake[2].window_id, "model-group-a:seven_day");
        assert_eq!(parsed_snake[2].window_label, "Model Group A · Weekly");
        assert!((parsed_snake[2].used_percent.expect("used") - 25.0).abs() < 1e-6);

        // 3. 前後に非 JSON ログ行がある stdout と NDJSON を両方解析できる
        let noisy_multiline =
            format!("[info] loading quota summary...\n{grouped_json}\n[info] done\n");
        let parsed_noisy = parse_agy_usage_json(&noisy_multiline, now_ms).expect("noisy parsed");
        assert_eq!(parsed_noisy.len(), 4);

        let ndjson = "{\"event\":\"status\",\"message\":\"fetching\"}\n{\"data\":{\"groups\":[{\"displayName\":\"Model Group A\",\"buckets\":[{\"bucketId\":\"a-5h\",\"window\":\"5h\",\"remainingFraction\":0.8}]}]}}\n";
        let parsed_ndjson = parse_agy_usage_json(ndjson, now_ms).expect("ndjson parsed");
        assert_eq!(parsed_ndjson.len(), 1);
        assert_eq!(parsed_ndjson[0].window_id, "a-5h");
        assert_eq!(parsed_ndjson[0].window_label, "Model Group A · 5h");
        assert!((parsed_ndjson[0].used_percent.expect("used") - 20.0).abs() < 1e-6);

        // 4. remainingFraction の境界値（0.0, 0.56, 0.99, 1.0, 1.05, -0.1）で反転や破綻が起きないこと
        let fraction_cases = r#"{
          "groups": [
            {
              "displayName": "Fraction Edge Cases",
              "buckets": [
                { "bucketId": "f-zero", "window": "5h", "remainingFraction": 0.0 },
                { "bucketId": "f-mid", "window": "5h", "remainingFraction": 0.56 },
                { "bucketId": "f-high", "window": "5h", "remainingFraction": 0.99 },
                { "bucketId": "f-one", "window": "5h", "remainingFraction": 1.0 },
                { "bucketId": "f-over", "window": "5h", "remainingFraction": 1.05 },
                { "bucketId": "f-neg", "window": "5h", "remainingFraction": -0.1 }
              ]
            }
          ]
        }"#;
        let parsed_frac = parse_agy_usage_json(fraction_cases, now_ms).expect("fraction parsed");
        let frac_map: HashMap<&str, (f64, f64)> = parsed_frac
            .iter()
            .map(|w| {
                (
                    w.window_id.as_str(),
                    (
                        w.used_percent.expect("used"),
                        w.remaining_percent.expect("rem"),
                    ),
                )
            })
            .collect();
        assert_eq!(frac_map.len(), 5);
        assert!(!frac_map.contains_key("f-neg"));
        assert!((frac_map["f-zero"].0 - 100.0).abs() < 1e-6);
        assert!((frac_map["f-zero"].1 - 0.0).abs() < 1e-6);
        assert!((frac_map["f-mid"].0 - 44.0).abs() < 1e-6);
        assert!((frac_map["f-mid"].1 - 56.0).abs() < 1e-6);
        assert!((frac_map["f-high"].0 - 1.0).abs() < 1e-6);
        assert!((frac_map["f-high"].1 - 99.0).abs() < 1e-6);
        assert!((frac_map["f-one"].0 - 0.0).abs() < 1e-6);
        assert!((frac_map["f-one"].1 - 100.0).abs() < 1e-6);
        assert!((frac_map["f-over"].0 - 0.0).abs() < 1e-6);
        assert!((frac_map["f-over"].1 - 100.0).abs() < 1e-6);

        // 5. 15 行以上の角括弧付きログ行（`{`/`}` 含む）＋ネストした非クォータ JSON の後に続く複数行 JSON を抽出できる
        let mut heavy_noisy = String::new();
        for idx in 0..18 {
            heavy_noisy.push_str(&format!(
                "[2026-12-18T15:00:{idx:02}Z] [INFO] [agy] [auth] trace={{step:{idx}, ok:true}}\n"
            ));
        }
        heavy_noisy.push_str(
            r#"{
  "event": "diagnostic",
  "meta": {
    "nested": {
      "flags": [{ "a": 1 }, { "b": 2 }]
    }
  }
}
"#,
        );
        heavy_noisy.push_str(grouped_json);
        heavy_noisy.push_str("\n[2026-12-18T15:00:59Z] [INFO] [agy] done\n");
        let parsed_heavy = parse_agy_usage_json(&heavy_noisy, now_ms).expect("heavy noisy parsed");
        assert_eq!(parsed_heavy.len(), 4);
        assert_eq!(parsed_heavy[0].window_id, "gemini-5h");

        // 6. 異なるグループ間の bucketId / slug 衝突は `:g{group_idx}` で識別し、同一グループ内重複のみ排除する
        let collision_json = r#"{
          "groups": [
            {
              "displayName": "Model Group!",
              "buckets": [
                { "bucketId": "shared-5h", "window": "5h", "remainingFraction": 0.9 },
                { "bucketId": "shared-5h", "window": "5h", "remainingFraction": 0.5 },
                { "window": "weekly", "remainingFraction": 0.8 }
              ]
            },
            {
              "displayName": "Model Group?",
              "buckets": [
                { "bucketId": "shared-5h", "window": "5h", "remainingFraction": 0.4 },
                { "window": "weekly", "remainingFraction": 0.3 }
              ]
            }
          ]
        }"#;
        let parsed_collision =
            parse_agy_usage_json(collision_json, now_ms).expect("collision parsed");
        let collision_ids: Vec<&str> = parsed_collision
            .iter()
            .map(|w| w.window_id.as_str())
            .collect();
        assert_eq!(
            collision_ids,
            vec![
                "shared-5h",
                "shared-5h:g1",
                "model-group:weekly",
                "model-group:weekly:g1",
            ]
        );
        assert!((parsed_collision[0].used_percent.expect("used") - 10.0).abs() < 1e-6);
        assert!((parsed_collision[1].used_percent.expect("used") - 60.0).abs() < 1e-6);
        assert!((parsed_collision[2].used_percent.expect("used") - 20.0).abs() < 1e-6);
        assert!((parsed_collision[3].used_percent.expect("used") - 70.0).abs() < 1e-6);
    }

    #[test]
    fn agy_usage_json_parser_supports_command_data_groups_envelope() {
        let now_ms = (days_from_civil(2026, 12, 19) as u64) * MS_PER_DAY + 3 * MS_PER_HOUR;
        let reset_5h_ms = (days_from_civil(2026, 12, 19) as u64) * MS_PER_DAY
            + 6 * MS_PER_HOUR
            + 18 * 60_000
            + 57_000;
        let reset_weekly_ms = (days_from_civil(2026, 12, 21) as u64) * MS_PER_DAY
            + 6 * MS_PER_HOUR
            + 48 * 60_000
            + 56_000;

        // 実機 `agy usage --json` の `command.data.groups` ラッパー形式（整数 remaining_fraction: 1 含む）
        let raw = r#"{
          "conversation_id": "",
          "status": "SUCCESS",
          "response": "Gemini Models\tWeekly Limit Remaining\t46%\t2026-12-21T06:48:56Z\n",
          "duration_seconds": 0,
          "num_turns": 0,
          "usage": {
            "input_tokens": 0,
            "output_tokens": 0,
            "total_tokens": 0
          },
          "command": {
            "name": "usage",
            "data": {
              "description": "Quota summary",
              "groups": [
                {
                  "name": "Gemini Models",
                  "buckets": [
                    {
                      "id": "gemini-weekly",
                      "name": "Weekly Limit Remaining",
                      "window": "weekly",
                      "remaining_fraction": 0.45647093653678894,
                      "reset_time": "2026-12-21T06:48:56Z"
                    },
                    {
                      "id": "gemini-5h",
                      "name": "Five Hour Limit Remaining",
                      "window": "5h",
                      "remaining_fraction": 0.8974575996398926,
                      "reset_time": "2026-12-19T06:18:57Z"
                    }
                  ]
                },
                {
                  "name": "Claude and GPT models",
                  "buckets": [
                    {
                      "id": "3p-weekly",
                      "name": "Weekly Limit Remaining",
                      "window": "weekly",
                      "remaining_fraction": 1
                    },
                    {
                      "id": "3p-5h",
                      "name": "Five Hour Limit Remaining",
                      "window": "5h",
                      "remaining_fraction": 1
                    }
                  ]
                }
              ]
            }
          }
        }"#;

        let parsed = parse_agy_usage_json(raw, now_ms).expect("command.data.groups parsed");
        assert_eq!(parsed.len(), 4);

        let labels: Vec<&str> = parsed.iter().map(|w| w.window_label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Gemini Models · 5h",
                "Claude and GPT models · 5h",
                "Gemini Models · Weekly",
                "Claude and GPT models · Weekly",
            ]
        );
        let ids: Vec<&str> = parsed.iter().map(|w| w.window_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "gemini-models:gemini-5h",
                "claude-and-gpt-models:3p-5h",
                "gemini-models:gemini-weekly",
                "claude-and-gpt-models:3p-weekly",
            ]
        );
        assert!((parsed[0].remaining_percent.expect("rem") - 89.74575996398926).abs() < 1e-6);
        assert!((parsed[0].used_percent.expect("used") - 10.254240036010742).abs() < 1e-6);
        assert_eq!(parsed[0].resets_at_ms, Some(reset_5h_ms));

        assert!((parsed[1].remaining_percent.expect("rem") - 100.0).abs() < 1e-6);
        assert!((parsed[1].used_percent.expect("used") - 0.0).abs() < 1e-6);
        assert_eq!(parsed[1].resets_at_ms, None);

        assert!((parsed[2].remaining_percent.expect("rem") - 45.647093653678894).abs() < 1e-6);
        assert!((parsed[2].used_percent.expect("used") - 54.352906346321106).abs() < 1e-6);
        assert_eq!(parsed[2].resets_at_ms, Some(reset_weekly_ms));

        assert!((parsed[3].remaining_percent.expect("rem") - 100.0).abs() < 1e-6);
        assert!((parsed[3].used_percent.expect("used") - 0.0).abs() < 1e-6);
        assert_eq!(parsed[3].resets_at_ms, None);
    }

    #[tokio::test]
    async fn agy_probe_uses_singleflight_cache_and_respects_remote_probe_guard() {
        // 1. テスト環境では remote_quota_probe_allowed() が false（allow_remote_usage_probe 既定も false）
        assert!(!remote_quota_probe_allowed());
        assert!(!crate::DaemonOptions::default().allow_remote_usage_probe);

        // 2. 存在しないバイナリでも並列呼び出しは singleflight + 負キャッシュ（60s）で安全に None を返す
        let now_ms = 1_800_000_000_000u64;
        let missing_bin = "nonexistent-agy-probe-test-bin-255";
        let (r1, r2) = tokio::join!(
            probe_agy_quota_windows_cached(
                Some(missing_bin),
                Some("/nonexistent-agy-home"),
                now_ms,
                false
            ),
            probe_agy_quota_windows_cached(
                Some(missing_bin),
                Some("/nonexistent-agy-home"),
                now_ms,
                false
            ),
        );
        assert!(r1.is_none());
        assert!(r2.is_none());

        let key = AgyQuotaCacheKey {
            binary_override: Some(missing_bin.to_owned()),
            home_dir: Some("/nonexistent-agy-home".to_owned()),
        };
        let cached = agy_quota_cache()
            .lock()
            .expect("lock agy cache")
            .get(&key)
            .map(|entry| (entry.fetched_at_ms, entry.ttl_ms, entry.windows.is_none()));
        assert_eq!(cached, Some((now_ms, AGY_QUOTA_CACHE_TTL_ERR_MS, true)));
    }

    #[tokio::test]
    async fn external_scan_swr_returns_stale_immediately_and_force_refresh_bypasses_cache() {
        let tmp_dir = tempfile::tempdir().expect("tempdir");
        let proj_dir = tmp_dir.path().join("proj-swr-256");
        std::fs::create_dir_all(&proj_dir).expect("create proj dir");

        let base_ms = unix_time_ms();
        let scan_since_ms = 0u64;
        let file_path = proj_dir.join("session-swr.jsonl");
        let line1 = r#"{"type":"assistant","sessionId":"swr-s1","timestamp":"2027-01-17T06:00:00.000Z","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
        std::fs::write(&file_path, format!("{line1}\n")).expect("write initial jsonl");

        // 1. コールド初回取得: ローカル小ディレクトリなので 450ms 予算内に同期完了する
        let first = scan_claude_local_usage_cached(
            vec![tmp_dir.path().to_path_buf()],
            scan_since_ms,
            base_ms,
            false,
        )
        .await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].input_tokens, 100);

        // ファイルを更新してもソフト TTL（30s）内は Fresh ヒットで旧値を即座に返す
        let line2 = r#"{"type":"assistant","sessionId":"swr-s1","timestamp":"2027-01-17T06:01:00.000Z","message":{"id":"m2","model":"claude-sonnet-4-6","usage":{"input_tokens":250,"output_tokens":75,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
        std::fs::write(&file_path, format!("{line1}\n{line2}\n")).expect("append jsonl");

        let fresh = scan_claude_local_usage_cached(
            vec![tmp_dir.path().to_path_buf()],
            scan_since_ms,
            base_ms + EXTERNAL_SCAN_CACHE_TTL_MS - 1,
            false,
        )
        .await;
        assert_eq!(fresh.len(), 1);

        // 2. ソフト TTL 超過・Stale 窓（5 分）内: Stale 値を即座に返しつつバックグラウンドで再検証する
        let stale_now = base_ms + EXTERNAL_SCAN_CACHE_TTL_MS + 1_000;
        let stale_ret = scan_claude_local_usage_cached(
            vec![tmp_dir.path().to_path_buf()],
            scan_since_ms,
            stale_now,
            false,
        )
        .await;
        assert_eq!(stale_ret.len(), 1);

        // バックグラウンド再検証の完了を待つと、次回参照では最新 2 件が Fresh ヒットする
        let mut refreshed = false;
        for _ in 0..40 {
            let next = scan_claude_local_usage_cached(
                vec![tmp_dir.path().to_path_buf()],
                scan_since_ms,
                stale_now + 100,
                false,
            )
            .await;
            if next.len() == 2 {
                refreshed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(refreshed, "background SWR refresh should update cache");

        // 3. force_refresh = true は Fresh キャッシュをバイパスして最新ファイルを即時取得する
        let line3 = r#"{"type":"assistant","sessionId":"swr-s1","timestamp":"2027-01-17T06:02:00.000Z","message":{"id":"m3","model":"claude-sonnet-4-6","usage":{"input_tokens":300,"output_tokens":90,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
        std::fs::write(&file_path, format!("{line1}\n{line2}\n{line3}\n"))
            .expect("append third line");

        let forced = scan_claude_local_usage_cached(
            vec![tmp_dir.path().to_path_buf()],
            scan_since_ms,
            stale_now + 200,
            true,
        )
        .await;
        assert_eq!(forced.len(), 3);
    }

    #[tokio::test]
    async fn agy_and_oauth_quota_caches_support_swr_stale_lookup_and_force_refresh() {
        let base_ms = 1_800_600_000_000u64;
        let missing_bin = "nonexistent-agy-swr-test-bin-256";
        let key = AgyQuotaCacheKey {
            binary_override: Some(missing_bin.to_owned()),
            home_dir: Some("/nonexistent-agy-swr-home".to_owned()),
        };
        let stale_window = UsageQuotaWindow {
            provider_id: "acp:agy".to_owned(),
            provider_display_name: "AGY (ACP)".to_owned(),
            window_id: "gemini-5h".to_owned(),
            window_label: "Gemini · 5h".to_owned(),
            measure_kind: QuotaWindowMeasureKind::ExactLimit,
            remaining_percent: Some(80.0),
            used_percent: Some(20.0),
            source_kind: Some(QuotaWindowSourceKind::OfficialTelemetry),
            used_value: 20,
            limit_value: Some(100),
            value_unit: "percent".to_owned(),
            resets_at_ms: None,
        };
        {
            let mut guard = agy_quota_cache().lock().expect("lock agy cache");
            guard.insert(
                key.clone(),
                AgyQuotaCacheEntry {
                    fetched_at_ms: base_ms,
                    ttl_ms: AGY_QUOTA_CACHE_TTL_OK_MS,
                    windows: Some(vec![stale_window.clone()]),
                },
            );
        }

        // 1. ソフト TTL 超過かつ Stale 窓内（15 分）は force_refresh=false で Stale 値を即座に返す
        let stale_now = base_ms + AGY_QUOTA_CACHE_TTL_OK_MS + 5_000;
        let got_stale = probe_agy_quota_windows_cached(
            Some(missing_bin),
            Some("/nonexistent-agy-swr-home"),
            stale_now,
            false,
        )
        .await;
        assert_eq!(
            got_stale.as_deref(),
            Some(std::slice::from_ref(&stale_window))
        );

        // 2. force_refresh=true はキャッシュをバイパスし、存在しないバイナリの実プローブ結果（None）を返す
        let forced = probe_agy_quota_windows_cached(
            Some(missing_bin),
            Some("/nonexistent-agy-swr-home"),
            stale_now + 100,
            true,
        )
        .await;
        assert!(forced.is_none());

        // 3. OAuthQuotaCache::lookup_latest_for_home の Fresh / Stale / Miss 境界を検証
        let mut oauth_cache = OAuthQuotaCache::new(4);
        let tel = PlanQuotaTelemetry {
            primary: Some(PlanQuotaWindow {
                used_percent: 25.0,
                resets_at_ms: None,
                window_minutes: Some(300),
            }),
            secondary: None,
        };
        oauth_cache.insert(
            OAuthQuotaCacheKey {
                provider: "claude",
                home_override: "/tmp/oauth-swr".to_owned(),
                token_sha256: "tok-hash".to_owned(),
            },
            Some(tel),
            base_ms,
            OAUTH_QUOTA_CACHE_TTL_OK_MS,
        );
        assert!(matches!(
            oauth_cache.lookup_latest_for_home(
                "claude",
                "/tmp/oauth-swr",
                base_ms + 1_000,
                QUOTA_PROBE_STALE_TTL_MS
            ),
            CacheLookup::Fresh(Some(_))
        ));
        assert!(matches!(
            oauth_cache.lookup_latest_for_home(
                "claude",
                "/tmp/oauth-swr",
                base_ms + OAUTH_QUOTA_CACHE_TTL_OK_MS + 1_000,
                QUOTA_PROBE_STALE_TTL_MS
            ),
            CacheLookup::Stale(Some(_))
        ));
        assert!(matches!(
            oauth_cache.lookup_latest_for_home(
                "claude",
                "/tmp/oauth-swr",
                base_ms + QUOTA_PROBE_STALE_TTL_MS + 1_000,
                QUOTA_PROBE_STALE_TTL_MS
            ),
            CacheLookup::Miss
        ));
    }

    #[tokio::test]
    async fn startup_usage_warmup_respects_shutdown_cancellation() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. 遅延中に shutdown が届いた場合は予熱を実行せず即座に終了する
        let (tx, rx) = tokio::sync::watch::channel::<Option<crate::ShutdownMode>>(None);
        let ran = Arc::new(AtomicBool::new(false));
        let ran_clone = Arc::clone(&ran);
        let handle = spawn_cancellable_warmup(rx, Duration::from_secs(60), move || async move {
            ran_clone.store(true, Ordering::SeqCst);
        });
        tx.send(Some(crate::ShutdownMode::TerminateWorkers))
            .expect("send shutdown");
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("warmup should exit promptly on shutdown")
            .expect("warmup task should not panic");
        assert!(!ran.load(Ordering::SeqCst));

        // 2. shutdown が来なければ遅延後に予熱が実行される
        let (_tx2, rx2) = tokio::sync::watch::channel::<Option<crate::ShutdownMode>>(None);
        let ran2 = Arc::new(AtomicBool::new(false));
        let ran2_clone = Arc::clone(&ran2);
        let handle2 =
            spawn_cancellable_warmup(rx2, Duration::from_millis(10), move || async move {
                ran2_clone.store(true, Ordering::SeqCst);
            });
        tokio::time::timeout(Duration::from_secs(1), handle2)
            .await
            .expect("warmup should complete")
            .expect("warmup task should not panic");
        assert!(ran2.load(Ordering::SeqCst));
    }

    #[test]
    fn lookup_external_scan_cache_rejects_narrower_window_and_picks_freshest_covering_entry() {
        let base_ms = 1_800_700_000_000u64;
        let dirs = vec![PathBuf::from("/virtual/test-covering-lookup-256")];
        let bucket_90d = 10_000u64;
        let bucket_30d = 70_000u64;
        let bucket_7d = 100_000u64;

        let make_ev = |id: &str| ExternalUsageEvent {
            driver_id: "claude-cli".to_owned(),
            session_id: id.to_owned(),
            model_id: "claude-sonnet-4-6".to_owned(),
            timestamp_ms: base_ms,
            input_tokens: 10,
            output_tokens: 5,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
        };

        let key_7d = ExternalScanCacheKey {
            provider_id: "claude-cli",
            effective_dirs: dirs.clone(),
            scan_since_bucket_min: bucket_7d,
        };
        let key_30d = ExternalScanCacheKey {
            provider_id: "claude-cli",
            effective_dirs: dirs.clone(),
            scan_since_bucket_min: bucket_30d,
        };
        let key_90d = ExternalScanCacheKey {
            provider_id: "claude-cli",
            effective_dirs: dirs,
            scan_since_bucket_min: bucket_90d,
        };

        // 1. 7d エントリのみ存在する状態で 30d / 90d を要求しても包含されないため Miss になる
        {
            let mut guard = external_scan_cache().lock().expect("lock scan cache");
            guard.insert(
                key_7d.clone(),
                ExternalScanCacheEntry {
                    fetched_at_ms: base_ms,
                    events: Arc::new(vec![make_ev("ev-7d")]),
                    codex_telemetry: None,
                },
            );
        }
        assert!(matches!(
            lookup_external_scan_cache(&key_30d, base_ms + 1_000),
            CacheLookup::Miss
        ));
        assert!(matches!(
            lookup_external_scan_cache(&key_90d, base_ms + 1_000),
            CacheLookup::Miss
        ));

        // 2. 古い完全一致 30d より新しい包含 90d があれば、最新の 90d エントリを採用する
        {
            let mut guard = external_scan_cache().lock().expect("lock scan cache");
            guard.insert(
                key_30d.clone(),
                ExternalScanCacheEntry {
                    fetched_at_ms: base_ms,
                    events: Arc::new(vec![make_ev("ev-30d-old")]),
                    codex_telemetry: None,
                },
            );
            guard.insert(
                key_90d.clone(),
                ExternalScanCacheEntry {
                    fetched_at_ms: base_ms + 5_000,
                    events: Arc::new(vec![make_ev("ev-90d-1"), make_ev("ev-90d-2")]),
                    codex_telemetry: None,
                },
            );
        }
        match lookup_external_scan_cache(&key_30d, base_ms + 10_000) {
            CacheLookup::Fresh((events, _)) => {
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].session_id, "ev-90d-1");
            }
            _ => panic!("expected Fresh hit from fresher covering 90d entry"),
        }

        // 後始末
        if let Ok(mut guard) = external_scan_cache().lock() {
            guard.remove(&key_7d);
            guard.remove(&key_30d);
            guard.remove(&key_90d);
        }
    }

    #[test]
    fn keyed_in_flight_guard_releases_key_on_drop_and_panic() {
        static TEST_IN_FLIGHT: OnceLock<KeyedInFlight<&'static str>> = OnceLock::new();
        let registry = TEST_IN_FLIGHT.get_or_init(KeyedInFlight::new);

        // 1. 通常 Drop でキーが解放される
        {
            let _guard = registry.try_acquire("key-drop").expect("first acquire");
            assert!(registry.try_acquire("key-drop").is_none());
        }
        assert!(registry.try_acquire("key-drop").is_some());

        // 2. パニックによるアンワインドでも Drop でキーが解放される
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = registry.try_acquire("key-panic").expect("acquire");
            panic!("simulated panic while in-flight guard is held");
        }));
        assert!(panicked.is_err());
        assert!(
            registry.try_acquire("key-panic").is_some(),
            "key must be released after panic unwind"
        );
    }

    #[tokio::test]
    async fn oauth_rate_limit_backoff_respected_on_force_refresh_and_expired_negative_entries_miss()
    {
        let base_ms = 1_800_800_000_000u64;
        let mut cache = OAuthQuotaCache::new(4);
        let key_ok = OAuthQuotaCacheKey {
            provider: "claude",
            home_override: "/virtual/ok-home".to_owned(),
            token_sha256: "tok-ok".to_owned(),
        };
        let key_429 = OAuthQuotaCacheKey {
            provider: "codex",
            home_override: "/virtual/429-home".to_owned(),
            token_sha256: "tok-429".to_owned(),
        };
        let key_neg = OAuthQuotaCacheKey {
            provider: "claude",
            home_override: "/virtual/neg-home".to_owned(),
            token_sha256: "tok-neg".to_owned(),
        };
        let tel = PlanQuotaTelemetry {
            primary: Some(PlanQuotaWindow {
                used_percent: 42.0,
                resets_at_ms: None,
                window_minutes: Some(300),
            }),
            secondary: None,
        };

        // 1. 通常キャッシュは force_refresh=true でバイパスされるが、429 バックオフ中はバイパスされない
        cache.insert_with_rate_limit(key_ok.clone(), Some(tel), base_ms, 120_000, false);
        assert!(
            cache
                .get_for_refresh(&key_ok, base_ms + 1_000, false)
                .is_some()
        );
        assert!(
            cache
                .get_for_refresh(&key_ok, base_ms + 1_000, true)
                .is_none()
        );

        cache.insert_with_rate_limit(key_429.clone(), None, base_ms, 300_000, true);
        assert_eq!(
            cache.get_for_refresh(&key_429, base_ms + 10_000, false),
            Some(None)
        );
        assert_eq!(
            cache.get_for_refresh(&key_429, base_ms + 10_000, true),
            Some(None)
        );
        // バックオフ期限超過後は再取得を許可する
        assert!(
            cache
                .get_for_refresh(&key_429, base_ms + 300_001, true)
                .is_none()
        );

        // 2. 期限切れの負キャッシュ（None）は Stale(None) ではなく Miss を返す
        cache.insert_with_rate_limit(key_neg, None, base_ms, OAUTH_QUOTA_CACHE_TTL_ERR_MS, false);
        assert!(matches!(
            cache.lookup_latest_for_home(
                "claude",
                "/virtual/neg-home",
                base_ms + 1_000,
                QUOTA_PROBE_STALE_TTL_MS
            ),
            CacheLookup::Fresh(None)
        ));
        assert!(matches!(
            cache.lookup_latest_for_home(
                "claude",
                "/virtual/neg-home",
                base_ms + OAUTH_QUOTA_CACHE_TTL_ERR_MS + 1_000,
                QUOTA_PROBE_STALE_TTL_MS
            ),
            CacheLookup::Miss
        ));

        // 3. AGY クォータキャッシュでも期限切れ None エントリは Miss 扱いとなり再プローブが走る
        let agy_bin = "nonexistent-agy-neg-miss-test-256";
        let agy_home = "/virtual/agy-neg-miss";
        let agy_key = AgyQuotaCacheKey {
            binary_override: Some(agy_bin.to_owned()),
            home_dir: Some(agy_home.to_owned()),
        };
        {
            let mut guard = agy_quota_cache().lock().expect("lock agy cache");
            guard.insert(
                agy_key.clone(),
                AgyQuotaCacheEntry {
                    fetched_at_ms: base_ms,
                    ttl_ms: AGY_QUOTA_CACHE_TTL_ERR_MS,
                    windows: None,
                },
            );
        }
        let after_err_ttl = base_ms + AGY_QUOTA_CACHE_TTL_ERR_MS + 5_000;
        let res =
            probe_agy_quota_windows_cached(Some(agy_bin), Some(agy_home), after_err_ttl, false)
                .await;
        assert!(res.is_none());
        let updated_fetched_at = agy_quota_cache()
            .lock()
            .expect("lock agy cache")
            .get(&agy_key)
            .map(|e| e.fetched_at_ms);
        assert_eq!(
            updated_fetched_at,
            Some(after_err_ttl),
            "expired negative AGY entry must trigger fresh probe instead of Stale(None)"
        );
    }
}
