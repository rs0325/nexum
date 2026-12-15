//! `v1.5` 右ペイン向け使用量・コスト・残り利用枠サマリ (`usage.summary`)。

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use nexum_contracts::{
    AuthLayer, BudgetGaugeItem, DriverDescriptor, HarnessConfig, ProviderAuthScheme,
    ProviderPresetDescriptor, ProviderQuotaNote, QuotaNoteKind, QuotaWindowMeasureKind,
    SessionBudgetGauge, SessionUsageBreakdown, UsageDailyPoint, UsageDailyProviderCell,
    UsageModelBreakdown, UsagePeriod, UsagePeriodSummary, UsageProviderBreakdown, UsageQuotaWindow,
    UsageSummaryParams, UsageSummaryResult, UsageWindowTotals,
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
    let mut active_session_context_used: Option<u64> = None;
    let mut active_session_context_limit: Option<u64> = None;
    let mut candidate_sessions: Vec<SessionUsageBreakdown> = Vec::with_capacity(rows.len());

    for row in rows {
        let auth_layer = driver_auth_map
            .get(&row.driver_id)
            .copied()
            .unwrap_or(AuthLayer::Mock);

        let (pricing, model_label, budget_policy, resolved_context_limit) =
            if row.driver_id == BUILTIN_HARNESS_DRIVER_ID {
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
                    let ctx_limit = lookup_context_window_tokens(
                        &state.providers,
                        Some(&route.provider_id),
                        &route.model_id,
                    );
                    let label = Some(format!("{}::{}", route.provider_id, route.model_id));
                    (
                        pricing,
                        label,
                        Some((cfg.name, cfg.policy.budget)),
                        ctx_limit,
                    )
                } else {
                    let (pricing, ctx_limit) = row
                        .model_override
                        .as_deref()
                        .map(|raw| {
                            let (pid, mid) = split_model_override(raw);
                            (
                                lookup_model_pricing(&state.providers, pid, mid),
                                lookup_context_window_tokens(&state.providers, pid, mid),
                            )
                        })
                        .unwrap_or((None, None));
                    (pricing, row.model_override.clone(), None, ctx_limit)
                }
            } else {
                let (pricing, ctx_limit) = row
                    .model_override
                    .as_deref()
                    .map(|raw| {
                        let (pid, mid) = split_model_override(raw);
                        (
                            lookup_model_pricing(&state.providers, pid, mid),
                            lookup_context_window_tokens(&state.providers, pid, mid),
                        )
                    })
                    .unwrap_or((None, None));
                (pricing, row.model_override.clone(), None, ctx_limit)
            };

        let exclusive_cache = is_exclusive_cache_input(&row.driver_id, model_label.as_deref());
        let last_event_context_tokens = row
            .events
            .last()
            .map(|ev| {
                compute_context_window_used_tokens(
                    ev.input_tokens,
                    ev.cached_input_tokens,
                    ev.cache_creation_input_tokens,
                    exclusive_cache,
                )
            })
            .filter(|&used| used > 0);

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
            active_session_context_used = last_event_context_tokens;
            active_session_context_limit = resolved_context_limit;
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

    let quota_windows = build_quota_windows(
        captured_at_ms,
        active_session.as_ref(),
        active_session_context_used,
        active_session_context_limit,
        &driver_descriptors,
        &driver_display_map,
        &rolling_5h,
        &rolling_7d,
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

/// 最新イベントの総コンテキスト占有トークン数を、排他/包含カウント仕様に応じて算出する。
fn compute_context_window_used_tokens(
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_input_tokens: u64,
    exclusive_cache_input: bool,
) -> u64 {
    if exclusive_cache_input {
        input_tokens
            .saturating_add(cached_input_tokens)
            .saturating_add(cache_creation_input_tokens)
    } else {
        input_tokens
            .max(cached_input_tokens)
            .saturating_add(cache_creation_input_tokens)
    }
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

fn lookup_context_window_tokens(
    providers: &[ProviderPresetDescriptor],
    provider_hint: Option<&str>,
    model_id: &str,
) -> Option<u64> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return None;
    }

    let find_in_provider = |p: &ProviderPresetDescriptor| -> Option<u64> {
        p.models
            .iter()
            .find(|m| m.model_id == trimmed)
            .map(|m| m.context_window_tokens)
            .filter(|&v| v > 0)
    };

    if let Some(pid) = provider_hint.map(str::trim).filter(|s| !s.is_empty())
        && let Some(found) = providers
            .iter()
            .find(|p| p.provider_id == pid)
            .and_then(find_in_provider)
    {
        return Some(found);
    }
    if let Some(found) = providers.iter().find_map(find_in_provider) {
        return Some(found);
    }

    let key = normalize_model_key(trimmed);
    if key.contains("claude") {
        Some(200_000)
    } else if key.starts_with("gpt-4.1") || key.starts_with("gemini-") {
        Some(1_048_576)
    } else if key.starts_with("gpt-5") {
        Some(400_000)
    } else if key == "o3" || key.starts_with("o3-") || key.starts_with("o4-mini") {
        Some(200_000)
    } else if key.starts_with("gpt-4o") {
        Some(128_000)
    } else {
        None
    }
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

fn remaining_percent_from_used_limit(used: f64, limit: f64) -> f64 {
    if !limit.is_finite() || limit <= 0.0 {
        return 0.0;
    }
    let safe_used = if used.is_finite() && used >= 0.0 {
        used
    } else {
        0.0
    };
    let ratio = (safe_used / limit).clamp(0.0, 1.0);
    ((1.0 - ratio) * 100.0).clamp(0.0, 100.0)
}

#[allow(clippy::too_many_arguments)]
fn build_quota_windows(
    captured_at_ms: u64,
    active_session: Option<&SessionUsageBreakdown>,
    active_session_context_used: Option<u64>,
    active_session_context_limit: Option<u64>,
    driver_descriptors: &[DriverDescriptor],
    driver_display_map: &HashMap<String, String>,
    rolling_5h: &[RollingDriverUsageRow],
    rolling_7d: &[RollingDriverUsageRow],
) -> Vec<UsageQuotaWindow> {
    let mut windows = Vec::new();

    // 1. ExactLimit: アクティブセッションのハーネス予算上限・コンテキスト枠
    if let Some(active) = active_session {
        let provider_display_name =
            format_provider_display_name(&active.driver_id, driver_display_map);

        if let Some(gauge) = active.budget_gauge.as_ref().filter(|g| g.limits_configured) {
            if let Some(cost_g) = gauge.cost_usd.as_ref().filter(|g| g.limit > 0.0) {
                windows.push(UsageQuotaWindow {
                    provider_id: active.driver_id.clone(),
                    provider_display_name: provider_display_name.clone(),
                    window_id: "harness_cost".to_owned(),
                    window_label: "ハーネス予算 (コスト)".to_owned(),
                    measure_kind: QuotaWindowMeasureKind::ExactLimit,
                    remaining_percent: Some(remaining_percent_from_used_limit(
                        cost_g.used,
                        cost_g.limit,
                    )),
                    used_percent: None,
                    source_kind: None,
                    used_value: (cost_g.used * 1_000_000.0).max(0.0).round() as u64,
                    limit_value: Some((cost_g.limit * 1_000_000.0).max(0.0).round() as u64),
                    value_unit: "microdollars".to_owned(),
                    resets_at_ms: None,
                });
            }
            if let Some(tok_g) = gauge.input_tokens.as_ref().filter(|g| g.limit > 0.0) {
                windows.push(UsageQuotaWindow {
                    provider_id: active.driver_id.clone(),
                    provider_display_name: provider_display_name.clone(),
                    window_id: "harness_input_tokens".to_owned(),
                    window_label: "ハーネス予算 (入力トークン)".to_owned(),
                    measure_kind: QuotaWindowMeasureKind::ExactLimit,
                    remaining_percent: Some(remaining_percent_from_used_limit(
                        tok_g.used,
                        tok_g.limit,
                    )),
                    used_percent: None,
                    source_kind: None,
                    used_value: tok_g.used.max(0.0).round() as u64,
                    limit_value: Some(tok_g.limit.max(0.0).round() as u64),
                    value_unit: "tokens".to_owned(),
                    resets_at_ms: None,
                });
            }
            if let Some(turn_g) = gauge.turns.as_ref().filter(|g| g.limit > 0.0) {
                windows.push(UsageQuotaWindow {
                    provider_id: active.driver_id.clone(),
                    provider_display_name: provider_display_name.clone(),
                    window_id: "harness_turns".to_owned(),
                    window_label: "ハーネス予算 (ターン)".to_owned(),
                    measure_kind: QuotaWindowMeasureKind::ExactLimit,
                    remaining_percent: Some(remaining_percent_from_used_limit(
                        turn_g.used,
                        turn_g.limit,
                    )),
                    used_percent: None,
                    source_kind: None,
                    used_value: turn_g.used.max(0.0).round() as u64,
                    limit_value: Some(turn_g.limit.max(0.0).round() as u64),
                    value_unit: "turns".to_owned(),
                    resets_at_ms: None,
                });
            }
        }

        if let (Some(used_tokens), Some(limit_tokens)) = (
            active_session_context_used.filter(|&v| v > 0),
            active_session_context_limit.filter(|&v| v > 0),
        ) {
            windows.push(UsageQuotaWindow {
                provider_id: active.driver_id.clone(),
                provider_display_name,
                window_id: "context_window".to_owned(),
                window_label: "コンテキスト枠".to_owned(),
                measure_kind: QuotaWindowMeasureKind::ExactLimit,
                remaining_percent: Some(remaining_percent_from_used_limit(
                    used_tokens as f64,
                    limit_tokens as f64,
                )),
                used_percent: None,
                source_kind: None,
                used_value: used_tokens,
                limit_value: Some(limit_tokens),
                value_unit: "tokens".to_owned(),
                resets_at_ms: None,
            });
        }
    }

    // 2. ObservedWindowOnly: アクティブな外部 CLI ドライバーの 5h / 週間ローリング実測枠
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

        windows.push(UsageQuotaWindow {
            provider_id: driver_id.clone(),
            provider_display_name: display_name.clone(),
            window_id: "5h".to_owned(),
            window_label: "セッション (5h)".to_owned(),
            measure_kind: QuotaWindowMeasureKind::ObservedWindowOnly,
            remaining_percent: None,
            used_percent: None,
            source_kind: None,
            used_value: used_5h,
            limit_value: None,
            value_unit: "tokens".to_owned(),
            resets_at_ms: Some(resets_5h),
        });

        windows.push(UsageQuotaWindow {
            provider_id: driver_id,
            provider_display_name: display_name,
            window_id: "weekly".to_owned(),
            window_label: "週間 (7d)".to_owned(),
            measure_kind: QuotaWindowMeasureKind::ObservedWindowOnly,
            remaining_percent: None,
            used_percent: None,
            source_kind: None,
            used_value: used_7d,
            limit_value: None,
            value_unit: "tokens".to_owned(),
            resets_at_ms: Some(resets_7d),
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
            Some(40_000),
            Some(200_000),
            &drivers,
            &display_map,
            &rolling_5h,
            &rolling_7d,
        );

        let harness_cost = windows
            .iter()
            .find(|w| w.window_id == "harness_cost")
            .expect("harness_cost");
        assert_eq!(
            harness_cost.measure_kind,
            QuotaWindowMeasureKind::ExactLimit
        );
        assert!((harness_cost.remaining_percent.expect("pct") - 75.0).abs() < 1e-6);

        let ctx_win = windows
            .iter()
            .find(|w| w.window_id == "context_window")
            .expect("context_window");
        assert_eq!(ctx_win.measure_kind, QuotaWindowMeasureKind::ExactLimit);
        assert!((ctx_win.remaining_percent.expect("pct") - 80.0).abs() < 1e-6);

        let codex_5h = windows
            .iter()
            .find(|w| w.provider_id == "codex" && w.window_id == "5h")
            .expect("codex 5h");
        assert_eq!(
            codex_5h.measure_kind,
            QuotaWindowMeasureKind::ObservedWindowOnly
        );
        assert_eq!(codex_5h.remaining_percent, None);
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
        assert_eq!(codex_weekly.remaining_percent, None);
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
        assert_eq!(claude_5h.remaining_percent, None);
        assert!(claude_5h.resets_at_ms.is_some());
    }

    #[test]
    fn context_window_sums_cached_tokens_for_claude_and_omits_zero_usage() {
        // Claude Code CLI (排他報告): input=500, cached=120_000, cache_creation=10_000 -> 130_500
        let claude_exclusive = is_exclusive_cache_input("claude-cli", Some("claude-sonnet-4-5"));
        assert!(claude_exclusive);
        let claude_used =
            compute_context_window_used_tokens(500, 120_000, 10_000, claude_exclusive);
        assert_eq!(claude_used, 130_500);

        // OpenAI / Codex (包含報告): input=120_000 (うち cached=100_000), cache_creation=0 -> 120_000
        let codex_exclusive = is_exclusive_cache_input("acp:codex", Some("gpt-5.4"));
        assert!(!codex_exclusive);
        let codex_used = compute_context_window_used_tokens(120_000, 100_000, 0, codex_exclusive);
        assert_eq!(codex_used, 120_000);

        // uncached_input_tokens: Claude は input >= cached でも減算しない、Codex は減算する
        assert_eq!(
            compute_uncached_input_tokens(500_000, 400_000, true),
            500_000
        );
        assert_eq!(
            compute_uncached_input_tokens(500_000, 400_000, false),
            100_000
        );

        let now_ms = 1_780_000_000_000u64;
        let active_claude = SessionUsageBreakdown {
            session_id: "s_claude".to_owned(),
            workspace_id: "ws1".to_owned(),
            title: "Claude Session".to_owned(),
            driver_id: "claude-cli".to_owned(),
            auth_layer: AuthLayer::PlanCli,
            model_label: Some("claude-sonnet-4-5".to_owned()),
            metrics: UsageMetricsBucket {
                turn_count: 1,
                input_tokens: 500,
                output_tokens: 1_000,
                cached_input_tokens: 120_000,
                cache_creation_input_tokens: 10_000,
                estimated_cost_usd: 0.0,
                unpriced_tokens: 0,
            },
            compaction_count: 0,
            budget_gauge: None,
        };
        let display_map = HashMap::new();

        // 130_500 / 200_000 -> 残り 34.75%
        let windows = build_quota_windows(
            now_ms,
            Some(&active_claude),
            Some(claude_used),
            Some(200_000),
            &[],
            &display_map,
            &[],
            &[],
        );
        let ctx_win = windows
            .iter()
            .find(|w| w.window_id == "context_window")
            .expect("context_window present");
        assert_eq!(ctx_win.provider_display_name, "Claude");
        assert_eq!(ctx_win.used_value, 130_500);
        assert_eq!(ctx_win.limit_value, Some(200_000));
        assert!((ctx_win.remaining_percent.expect("pct") - 34.75).abs() < 1e-6);

        // イベント 0 件（None）や占有 0（Some(0)）では context_window を出力しない
        for zero_used in [None, Some(0)] {
            let empty_windows = build_quota_windows(
                now_ms,
                Some(&active_claude),
                zero_used,
                Some(200_000),
                &[],
                &display_map,
                &[],
                &[],
            );
            assert!(
                empty_windows
                    .iter()
                    .all(|w| w.window_id != "context_window"),
                "context_window must not be emitted when used={zero_used:?}"
            );
        }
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
}
