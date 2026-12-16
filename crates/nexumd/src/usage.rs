//! `v1.5` 右ペイン向け使用量・コスト・残り利用枠サマリ (`usage.summary`)。

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use nexum_contracts::{
    AuthLayer, BudgetGaugeItem, DriverDescriptor, HarnessConfig, ProviderAuthScheme,
    ProviderPresetDescriptor, ProviderQuotaNote, QuotaNoteKind, QuotaWindowMeasureKind,
    QuotaWindowSourceKind, SessionBudgetGauge, SessionUsageBreakdown, UsageDailyPoint,
    UsageDailyProviderCell, UsageModelBreakdown, UsagePeriod, UsagePeriodSummary,
    UsageProviderBreakdown, UsageQuotaWindow, UsageSummaryParams, UsageSummaryResult,
    UsageWindowTotals,
};
use nexum_core::id::unix_time_ms;
use nexum_harness::config::HarnessRepository;
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_harness::llm::resolve_model_route;
use nexum_storage::{
    RollingDriverUsageRow, USAGE_MS_PER_DAY, USAGE_MS_PER_HOUR, UsageBucketGranularity,
    UsageWindowQueryResult, add_period_summary, aggregate_session_periods, clamp_tz_offset_minutes,
    lookup_model_pricing, split_model_override,
};

use crate::AppState;
use crate::rpc::RpcError;

const TOP_SESSIONS_LIMIT: usize = 20;
const MS_PER_MINUTE_I64: i64 = 60_000;
const MS_PER_HOUR: u64 = USAGE_MS_PER_HOUR;
const MS_PER_DAY: u64 = USAGE_MS_PER_DAY;
const ROLLING_5H_MS: u64 = 5 * MS_PER_HOUR;
const ROLLING_7D_MS: u64 = 7 * MS_PER_DAY;
const MAX_ALL_TIME_SERIES_DAYS: i64 = 365;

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

    let window_query = state
        .storage
        .query_usage_window_rows(
            window_spec.query_start_ms,
            window_spec.query_end_ms,
            tz_offset_minutes,
            window_spec.granularity,
        )
        .await?;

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

    let rolling_5h = state
        .storage
        .query_rolling_usage_by_driver(captured_at_ms.saturating_sub(ROLLING_5H_MS), captured_at_ms)
        .await?;
    let rolling_7d = state
        .storage
        .query_rolling_usage_by_driver(captured_at_ms.saturating_sub(ROLLING_7D_MS), captured_at_ms)
        .await?;

    let codex_conn = state
        .storage
        .get_provider_connection("acp:codex")
        .await
        .ok()
        .flatten();
    let codex_usage_enabled = codex_conn.as_ref().is_none_or(|c| c.usage_access_enabled);
    let codex_home_override = codex_conn.and_then(|c| c.home_dir);

    let codex_telemetry = if codex_usage_enabled {
        tokio::task::spawn_blocking(move || {
            let dirs = if let Some(raw_home) = codex_home_override.as_deref() {
                // home_dir 上書き時は指定ディレクトリのみをスキャンし、個人 ~/.codex/sessions との混在を防ぐ。
                vec![nexum_drivers::expand_tilde_path(raw_home).join("sessions")]
            } else {
                default_codex_sessions_dirs()
            };
            read_codex_local_telemetry_from_dirs(&dirs, captured_at_ms)
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    let quota_windows = build_quota_windows(
        captured_at_ms,
        active_session.as_ref(),
        &driver_descriptors,
        &driver_display_map,
        &rolling_5h,
        &rolling_7d,
        codex_telemetry.as_ref(),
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

const CODEX_TAIL_MAX_BYTES: u64 = 64 * 1024;
const CODEX_MAX_SCAN_FILES: usize = 256;
const CODEX_MAX_SCAN_DIRS: usize = 512;
const CODEX_MAX_SCAN_DEPTH: usize = 4;
const CODEX_MAX_CANDIDATE_FILES: usize = 8;

/// Codex CLI ローカルセッションログから抽出した単一クォータ枠。
#[derive(Debug, Clone, Copy, PartialEq)]
struct CodexRateLimitWindow {
    used_percent: f64,
    #[allow(dead_code)]
    window_minutes: Option<u64>,
    resets_at_ms: Option<u64>,
}

/// Codex CLI ローカルセッションログから抽出した最新レートリミット情報。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct CodexLocalTelemetry {
    primary: Option<CodexRateLimitWindow>,
    secondary: Option<CodexRateLimitWindow>,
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

/// 指定ディレクトリ群の最新 `rollout-*.jsonl` 末尾（最大 64 KiB、読み取り専用）から
/// Codex CLI の最新 `event_msg` (`payload.type == "token_count"`) レートリミットを抽出する。
fn read_codex_local_telemetry_from_dirs(
    dirs: &[PathBuf],
    now_ms: u64,
) -> Option<CodexLocalTelemetry> {
    let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut scanned_files = 0usize;
    let mut scanned_dirs = 0usize;

    for root in dirs {
        if scanned_files >= CODEX_MAX_SCAN_FILES || scanned_dirs >= CODEX_MAX_SCAN_DIRS {
            break;
        }
        if !root.is_dir() {
            continue;
        }
        collect_codex_rollout_files(
            root,
            0,
            &mut scanned_files,
            &mut scanned_dirs,
            &mut candidates,
        );
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    for (_, path) in candidates.into_iter().take(CODEX_MAX_CANDIDATE_FILES) {
        if let Some(bytes) = read_file_tail_readonly(&path, CODEX_TAIL_MAX_BYTES)
            && let Some(telemetry) = parse_codex_rate_limits_from_tail(&bytes, now_ms)
        {
            return Some(telemetry);
        }
    }
    None
}

fn collect_codex_rollout_files(
    dir: &Path,
    depth: usize,
    scanned_files: &mut usize,
    scanned_dirs: &mut usize,
    out: &mut Vec<(SystemTime, PathBuf)>,
) {
    if depth > CODEX_MAX_SCAN_DEPTH
        || *scanned_files >= CODEX_MAX_SCAN_FILES
        || *scanned_dirs >= CODEX_MAX_SCAN_DIRS
    {
        return;
    }
    *scanned_dirs += 1;
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<std::fs::DirEntry> = read_dir.flatten().collect();
    // 最新の YYYY/MM/DD/rollout-*.jsonl を優先走査するため各階層でエントリ名降順ソートする。
    entries.sort_by_key(|a| std::cmp::Reverse(a.file_name()));

    for entry in entries {
        if *scanned_files >= CODEX_MAX_SCAN_FILES || *scanned_dirs >= CODEX_MAX_SCAN_DIRS {
            break;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_codex_rollout_files(&path, depth + 1, scanned_files, scanned_dirs, out);
        } else if file_type.is_file() {
            *scanned_files += 1;
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                out.push((modified, path));
            }
        }
    }
}

fn read_file_tail_readonly(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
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

fn parse_codex_rate_limit_window(
    val: &serde_json::Value,
    now_ms: u64,
) -> Option<CodexRateLimitWindow> {
    let obj = val.as_object()?;
    let raw_used = obj.get("used_percent")?.as_f64()?;
    if !raw_used.is_finite() || raw_used < 0.0 {
        return None;
    }
    let used_percent = raw_used.clamp(0.0, 100.0);
    let window_minutes = obj
        .get("window_minutes")
        .and_then(serde_json::Value::as_u64);
    let resets_at_ms = obj.get("resets_at").and_then(normalize_epoch_to_ms);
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

fn parse_codex_rate_limits_from_tail(bytes: &[u8], now_ms: u64) -> Option<CodexLocalTelemetry> {
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(serde_json::Value::as_str) != Some("event_msg") {
            continue;
        }
        let Some(payload) = val.get("payload").and_then(serde_json::Value::as_object) else {
            continue;
        };
        if payload.get("type").and_then(serde_json::Value::as_str) != Some("token_count") {
            continue;
        }
        let Some(rate_limits) = payload
            .get("rate_limits")
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        let primary = rate_limits
            .get("primary")
            .and_then(|v| parse_codex_rate_limit_window(v, now_ms));
        let secondary = rate_limits
            .get("secondary")
            .and_then(|v| parse_codex_rate_limit_window(v, now_ms));
        if primary.is_some() || secondary.is_some() {
            return Some(CodexLocalTelemetry { primary, secondary });
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn build_quota_windows(
    captured_at_ms: u64,
    active_session: Option<&SessionUsageBreakdown>,
    driver_descriptors: &[DriverDescriptor],
    driver_display_map: &HashMap<String, String>,
    rolling_5h: &[RollingDriverUsageRow],
    rolling_7d: &[RollingDriverUsageRow],
    codex_telemetry: Option<&CodexLocalTelemetry>,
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

    // 2. 外部定額 CLI ドライバーの 5h / 週間枠（Codex 公式ローカルテレメトリ優先・その他は観測フォールバック）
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
            if !is_mock {
                cli_driver_ids.insert(r.driver_id.clone());
            }
        }
    }

    for driver_id in cli_driver_ids {
        let display_name = format_provider_display_name(&driver_id, driver_display_map);
        let exclusive_cache = is_exclusive_cache_input(&driver_id, None);
        let is_codex = is_codex_driver_id(&driver_id);

        let (used_5h, resets_5h) = match rolling_5h_map.get(driver_id.as_str()) {
            Some(row) => {
                let (_, processed) = compute_processed_tokens(
                    row.input_tokens,
                    row.cached_input_tokens,
                    row.cache_creation_input_tokens,
                    row.output_tokens,
                    exclusive_cache,
                );
                let resets = row
                    .oldest_event_at_ms
                    .map(|t| t.saturating_add(ROLLING_5H_MS))
                    .unwrap_or_else(|| captured_at_ms.saturating_add(ROLLING_5H_MS));
                (processed, resets)
            }
            None => (0, captured_at_ms.saturating_add(ROLLING_5H_MS)),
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
                let resets = row
                    .oldest_event_at_ms
                    .map(|t| t.saturating_add(ROLLING_7D_MS))
                    .unwrap_or_else(|| captured_at_ms.saturating_add(ROLLING_7D_MS));
                (processed, resets)
            }
            None => (0, captured_at_ms.saturating_add(ROLLING_7D_MS)),
        };

        let primary_win = if is_codex {
            codex_telemetry.and_then(|t| t.primary)
        } else {
            None
        };
        let (measure_5h, used_pct_5h, rem_pct_5h, source_5h, eff_resets_5h) = match primary_win {
            Some(win) => (
                QuotaWindowMeasureKind::ExactLimit,
                Some(win.used_percent),
                Some((100.0 - win.used_percent).clamp(0.0, 100.0)),
                Some(QuotaWindowSourceKind::OfficialTelemetry),
                win.resets_at_ms.or(Some(resets_5h)),
            ),
            None => (
                QuotaWindowMeasureKind::ObservedWindowOnly,
                None,
                None,
                Some(QuotaWindowSourceKind::ObservedFallback),
                Some(resets_5h),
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

        let secondary_win = if is_codex {
            codex_telemetry.and_then(|t| t.secondary)
        } else {
            None
        };
        let (measure_7d, used_pct_7d, rem_pct_7d, source_7d, eff_resets_7d) = match secondary_win {
            Some(win) => (
                QuotaWindowMeasureKind::ExactLimit,
                Some(win.used_percent),
                Some((100.0 - win.used_percent).clamp(0.0, 100.0)),
                Some(QuotaWindowSourceKind::OfficialTelemetry),
                win.resets_at_ms.or(Some(resets_7d)),
            ),
            None => (
                QuotaWindowMeasureKind::ObservedWindowOnly,
                None,
                None,
                Some(QuotaWindowSourceKind::ObservedFallback),
                Some(resets_7d),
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
        assert!(claude_5h.resets_at_ms.is_some());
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
            Some(&telemetry),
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
}
