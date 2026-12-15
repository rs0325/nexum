//! `v1.5` 右ペイン向け使用量・コスト・残り利用枠サマリ (`usage.summary`)。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use nexum_contracts::{
    AuthLayer, BudgetGaugeItem, HarnessConfig, ProviderAuthScheme, ProviderQuotaNote,
    QuotaNoteKind, SessionBudgetGauge, SessionUsageBreakdown, UsagePeriodSummary,
    UsageSummaryParams, UsageSummaryResult, UsageWindowTotals,
};
use nexum_core::id::unix_time_ms;
use nexum_harness::config::HarnessRepository;
use nexum_harness::dag::BUILTIN_HARNESS_DRIVER_ID;
use nexum_harness::llm::resolve_model_route;
use nexum_storage::{
    add_period_summary, aggregate_session_periods, lookup_model_pricing, split_model_override,
};

use crate::AppState;
use crate::rpc::RpcError;

const TOP_SESSIONS_LIMIT: usize = 20;
const MS_PER_DAY: u64 = 86_400_000;

/// `usage.summary` RPC を集計して返す。
pub(crate) async fn build_usage_summary(
    state: &Arc<AppState>,
    params: UsageSummaryParams,
) -> Result<UsageSummaryResult, RpcError> {
    let captured_at_ms = unix_time_ms();
    let today_start_ms = params
        .today_start_ms
        .unwrap_or_else(|| utc_start_of_day_ms(captured_at_ms));
    let month_start_ms = params
        .month_start_ms
        .unwrap_or_else(|| utc_start_of_month_ms(captured_at_ms));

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

    Ok(UsageSummaryResult {
        captured_at_ms,
        global,
        workspace: workspace_summary,
        active_session,
        top_sessions: candidate_sessions,
        quota_notes,
        selected_period: params.period.unwrap_or_default(),
        window_totals: UsageWindowTotals::default(),
        cache_savings_microdollars: 0,
        by_provider: Vec::new(),
        by_model: Vec::new(),
        daily_series: Vec::new(),
        quota_windows: Vec::new(),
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

fn utc_start_of_day_ms(now_ms: u64) -> u64 {
    now_ms - (now_ms % MS_PER_DAY)
}

fn utc_start_of_month_ms(now_ms: u64) -> u64 {
    let days_since_epoch = (now_ms / MS_PER_DAY) as i64;
    let (year, month, _day) = civil_from_days(days_since_epoch);
    let first_of_month_days = days_from_civil(year, month, 1);
    u64::try_from(first_of_month_days)
        .unwrap_or(0)
        .saturating_mul(MS_PER_DAY)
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
