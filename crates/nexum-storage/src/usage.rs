//! `v1.5` 使用量・コスト・ターン数集計クエリ（`session_events` 部分インデックス経由）。

use std::collections::HashMap;

use nexum_contracts::{
    NormalizedAgentEvent, ProviderPresetDescriptor, UsageMetricsBucket, UsagePeriodSummary,
};
use sqlx::FromRow;

use crate::{SqliteStorage, StorageError, i64_to_u64, u64_to_i64};

/// `tz_offset_minutes` の最小許容値（UTC+14:00 相当: `-840` 分）。
pub const MIN_TZ_OFFSET_MINUTES: i32 = -840;
/// `tz_offset_minutes` の最大許容値（UTC-14:00 相当: `+840` 分）。
pub const MAX_TZ_OFFSET_MINUTES: i32 = 840;
/// 1 時間のミリ秒数。
pub const USAGE_MS_PER_HOUR: u64 = 3_600_000;
/// 1 日のミリ秒数。
pub const USAGE_MS_PER_DAY: u64 = 86_400_000;
const MS_PER_MINUTE_I64: i64 = 60_000;

/// 時系列バケットの粒度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageBucketGranularity {
    /// 1 時間刻み（`24h` / `today` 用）。
    Hourly,
    /// 1 日刻み（`7d` / `30d` / `90d` / `this_month` / `all_time` 用）。
    Daily,
}

impl UsageBucketGranularity {
    /// バケット 1 単位あたりのミリ秒数を返す。
    pub const fn bucket_size_ms(self) -> u64 {
        match self {
            Self::Hourly => USAGE_MS_PER_HOUR,
            Self::Daily => USAGE_MS_PER_DAY,
        }
    }
}

/// `tz_offset_minutes`（`UTC - local` 分）を `-840..=840` に安全クランプする。
pub fn clamp_tz_offset_minutes(tz_offset_minutes: i32) -> i32 {
    tz_offset_minutes.clamp(MIN_TZ_OFFSET_MINUTES, MAX_TZ_OFFSET_MINUTES)
}

/// 期間内のローカル日付/時間バケット × ドライバー × モデル別の SQLite 集計行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageWindowBucketRow {
    pub bucket_index: i64,
    pub bucket_start_ms: u64,
    pub workspace_id: String,
    pub driver_id: String,
    pub model_override: Option<String>,
    pub harness_name: Option<String>,
    pub harness_role: Option<String>,
    pub event_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub reported_cost_microdollars: u64,
    pub reported_cost_event_count: u64,
    pub unreported_input_tokens: u64,
    pub unreported_output_tokens: u64,
    pub unreported_cached_input_tokens: u64,
    pub unreported_cache_creation_input_tokens: u64,
}

/// 期間内に使用量イベントを持つユニークセッション参照（プロバイダー・モデル別セッション数算出用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageWindowSessionRef {
    pub session_id: String,
    pub workspace_id: String,
    pub driver_id: String,
    pub model_override: Option<String>,
    pub harness_name: Option<String>,
    pub harness_role: Option<String>,
}

/// `query_usage_window_rows` の集計結果一式。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageWindowQueryResult {
    pub rows: Vec<UsageWindowBucketRow>,
    pub sessions: Vec<UsageWindowSessionRef>,
    pub turn_count: u64,
}

/// ローリング期間（5 時間 / 7 日間等）のドライバー別消費集計行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollingDriverUsageRow {
    pub driver_id: String,
    pub session_count: u64,
    pub event_count: u64,
    pub turn_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub reported_cost_microdollars: u64,
    pub oldest_event_at_ms: Option<u64>,
}

/// 1 件の `usage_reported` イベントから抽出した正規化トークン・コストレコード。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedUsageEvent {
    pub created_at_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cost_microdollars: Option<u64>,
}

/// セッション単位の使用量集計用ローデータ。
#[derive(Debug, Clone)]
pub struct SessionUsageRowData {
    pub session_id: String,
    pub workspace_id: String,
    pub title: String,
    pub driver_id: String,
    pub model_override: Option<String>,
    pub harness_name: Option<String>,
    pub harness_role: Option<String>,
    pub compaction_count: u32,
    pub today_turns: u64,
    pub month_turns: u64,
    pub all_time_turns: u64,
    pub events: Vec<PersistedUsageEvent>,
}

/// 単一セッションの期間別集計結果（`nexum-storage` 単体検証・上位層集計共用）。
#[derive(Debug, Clone)]
pub struct SessionPeriodUsage {
    pub session_id: String,
    pub workspace_id: String,
    pub title: String,
    pub driver_id: String,
    pub model_override: Option<String>,
    pub harness_name: Option<String>,
    pub harness_role: Option<String>,
    pub compaction_count: u32,
    pub periods: UsagePeriodSummary,
}

/// ストレージ層で集計した全体・ワークスペース・セッション別使用量サマリ。
#[derive(Debug, Clone)]
pub struct StorageUsageSummary {
    pub global: UsagePeriodSummary,
    pub workspace: Option<UsagePeriodSummary>,
    pub sessions: Vec<SessionPeriodUsage>,
}

#[derive(FromRow)]
struct SessionMetaRow {
    session_id: String,
    workspace_id: String,
    title: String,
    driver_id: String,
    model_override: Option<String>,
    harness_name: Option<String>,
    harness_role: Option<String>,
}

#[derive(FromRow)]
struct UsageEventJoinRow {
    session_id: String,
    event_json: String,
    created_at_ms: i64,
}

#[derive(FromRow)]
struct TurnCountRow {
    session_id: String,
    today_turns: i64,
    month_turns: i64,
    all_time_turns: i64,
}

#[derive(FromRow)]
struct CompactionCountRow {
    session_id: String,
    compaction_count: i64,
}

#[derive(FromRow)]
struct UsageWindowBucketDbRow {
    bucket_index: i64,
    workspace_id: String,
    driver_id: String,
    model_override: Option<String>,
    harness_name: Option<String>,
    harness_role: Option<String>,
    event_count: i64,
    input_tokens: f64,
    output_tokens: f64,
    cached_input_tokens: f64,
    cache_creation_input_tokens: f64,
    reported_cost_microdollars: f64,
    reported_cost_event_count: i64,
    unreported_input_tokens: f64,
    unreported_output_tokens: f64,
    unreported_cached_input_tokens: f64,
    unreported_cache_creation_input_tokens: f64,
}

#[derive(FromRow)]
struct UsageWindowSessionDbRow {
    session_id: String,
    workspace_id: String,
    driver_id: String,
    model_override: Option<String>,
    harness_name: Option<String>,
    harness_role: Option<String>,
}

#[derive(FromRow)]
struct RollingDriverUsageDbRow {
    driver_id: String,
    session_count: i64,
    event_count: i64,
    input_tokens: f64,
    output_tokens: f64,
    cached_input_tokens: f64,
    cache_creation_input_tokens: f64,
    reported_cost_microdollars: f64,
    oldest_event_at_ms: Option<i64>,
}

/// SQLite `TOTAL(...)` の集計値（`f64`）を安全な非負 `u64` へクランプ変換する。
fn f64_total_to_u64(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else if value >= (u64::MAX as f64) {
        u64::MAX
    } else {
        value.round() as u64
    }
}

#[derive(FromRow)]
struct DriverTurnCountDbRow {
    driver_id: String,
    turn_count: i64,
}

/// 2 つの `UsageMetricsBucket` を加算合成する。
pub fn add_usage_bucket(dst: &mut UsageMetricsBucket, src: &UsageMetricsBucket) {
    dst.turn_count = dst.turn_count.saturating_add(src.turn_count);
    dst.input_tokens = dst.input_tokens.saturating_add(src.input_tokens);
    dst.output_tokens = dst.output_tokens.saturating_add(src.output_tokens);
    dst.cached_input_tokens = dst
        .cached_input_tokens
        .saturating_add(src.cached_input_tokens);
    dst.cache_creation_input_tokens = dst
        .cache_creation_input_tokens
        .saturating_add(src.cache_creation_input_tokens);
    dst.estimated_cost_usd += src.estimated_cost_usd;
    dst.unpriced_tokens = dst.unpriced_tokens.saturating_add(src.unpriced_tokens);
}

/// 2 つの `UsagePeriodSummary` を加算合成する。
pub fn add_period_summary(dst: &mut UsagePeriodSummary, src: &UsagePeriodSummary) {
    add_usage_bucket(&mut dst.today, &src.today);
    add_usage_bucket(&mut dst.this_month, &src.this_month);
    add_usage_bucket(&mut dst.all_time, &src.all_time);
}

/// プロバイダ単価表から `(input_cost_per_million_usd, output_cost_per_million_usd)` を検索する。
///
/// `provider_id` が `Some` の場合は該当プロバイダを優先検索し、`None` の場合は全プロバイダから `model_id` 一致を検索する。
pub fn lookup_model_pricing(
    providers: &[ProviderPresetDescriptor],
    provider_id: Option<&str>,
    model_id: &str,
) -> Option<(f64, f64)> {
    let trimmed_model = model_id.trim();
    if trimmed_model.is_empty() {
        return None;
    }

    let find_in_provider = |p: &ProviderPresetDescriptor| -> Option<(f64, f64)> {
        let model = p.models.iter().find(|m| m.model_id == trimmed_model)?;
        let input = model.input_cost_per_million_usd?;
        let output = model.output_cost_per_million_usd?;
        if input.is_finite() && input >= 0.0 && output.is_finite() && output >= 0.0 {
            Some((input, output))
        } else {
            None
        }
    };

    if let Some(pid) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
        return providers
            .iter()
            .find(|p| p.provider_id == pid)
            .and_then(find_in_provider);
    }

    providers.iter().find_map(find_in_provider)
}

/// `model_override`（`<provider_id>::<model_id>` または `<model_id>`）を分解する。
pub fn split_model_override(raw: &str) -> (Option<&str>, &str) {
    let trimmed = raw.trim();
    if let Some((provider_id, model_id)) = trimmed.split_once("::") {
        let pid = provider_id.trim();
        let mid = model_id.trim();
        if !pid.is_empty() && !mid.is_empty() {
            return (Some(pid), mid);
        }
    }
    (None, trimmed)
}

/// 1 セッション分のローデータと解決済み単価 `(input_rate, output_rate)` から 3 期間集計を算出する。
pub fn aggregate_session_periods(
    row: &SessionUsageRowData,
    today_start_ms: u64,
    month_start_ms: u64,
    pricing: Option<(f64, f64)>,
) -> UsagePeriodSummary {
    let mut summary = UsagePeriodSummary::default();
    summary.today.turn_count = row.today_turns;
    summary.this_month.turn_count = row.month_turns;
    summary.all_time.turn_count = row.all_time_turns;

    for ev in &row.events {
        let (cost_usd, unpriced) = if let Some(micro) = ev.cost_microdollars {
            (micro as f64 / 1_000_000.0, 0)
        } else if let Some((input_rate, output_rate)) = pricing {
            let cost = (ev.input_tokens as f64 / 1_000_000.0) * input_rate
                + (ev.output_tokens as f64 / 1_000_000.0) * output_rate;
            (
                if cost.is_finite() && cost >= 0.0 {
                    cost
                } else {
                    0.0
                },
                0,
            )
        } else {
            (0.0, ev.input_tokens.saturating_add(ev.output_tokens))
        };

        let apply = |bucket: &mut UsageMetricsBucket| {
            bucket.input_tokens = bucket.input_tokens.saturating_add(ev.input_tokens);
            bucket.output_tokens = bucket.output_tokens.saturating_add(ev.output_tokens);
            bucket.cached_input_tokens = bucket
                .cached_input_tokens
                .saturating_add(ev.cached_input_tokens);
            bucket.cache_creation_input_tokens = bucket
                .cache_creation_input_tokens
                .saturating_add(ev.cache_creation_input_tokens);
            bucket.estimated_cost_usd += cost_usd;
            bucket.unpriced_tokens = bucket.unpriced_tokens.saturating_add(unpriced);
        };

        apply(&mut summary.all_time);
        if ev.created_at_ms >= month_start_ms {
            apply(&mut summary.this_month);
        }
        if ev.created_at_ms >= today_start_ms {
            apply(&mut summary.today);
        }
    }

    summary
}

impl SqliteStorage {
    /// 部分インデックス `idx_session_events_usage_reported` / `idx_session_events_turn_started` を経由して
    /// 全セッション分の使用量・ターン数・コンパクション回数ローデータを収集する。
    pub async fn collect_usage_data(
        &self,
        today_start_ms: u64,
        month_start_ms: u64,
    ) -> Result<Vec<SessionUsageRowData>, StorageError> {
        let today_i64 = u64_to_i64(today_start_ms, "today_start_ms")?;
        let month_i64 = u64_to_i64(month_start_ms, "month_start_ms")?;

        let sessions: Vec<SessionMetaRow> = sqlx::query_as(
            "SELECT session_id, workspace_id, title, driver_id, model_override, \
                    harness_name, harness_role \
             FROM sessions \
             WHERE driver_id != 'system' \
             ORDER BY updated_at_ms DESC, session_id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        let usage_rows: Vec<UsageEventJoinRow> = sqlx::query_as(
            "SELECT session_id, event_json, created_at_ms \
             FROM session_events \
             WHERE event_kind = 'usage_reported' \
             ORDER BY created_at_ms ASC, seq_id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        let turn_rows: Vec<TurnCountRow> = sqlx::query_as(
            "SELECT session_id, \
                    SUM(CASE WHEN created_at_ms >= ?1 THEN 1 ELSE 0 END) AS today_turns, \
                    SUM(CASE WHEN created_at_ms >= ?2 THEN 1 ELSE 0 END) AS month_turns, \
                    COUNT(*) AS all_time_turns \
             FROM session_events \
             WHERE event_kind = 'turn_started' \
             GROUP BY session_id",
        )
        .bind(today_i64)
        .bind(month_i64)
        .fetch_all(&self.pool)
        .await?;

        let compaction_rows: Vec<CompactionCountRow> = sqlx::query_as(
            "SELECT session_id, COUNT(*) AS compaction_count \
             FROM session_compactions \
             GROUP BY session_id",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut events_by_session: HashMap<String, Vec<PersistedUsageEvent>> = HashMap::new();
        for row in usage_rows {
            let created_at_ms = i64_to_u64(row.created_at_ms, "session_events.created_at_ms")?;
            if let Ok(NormalizedAgentEvent::UsageReported {
                input_tokens,
                output_tokens,
                cached_input_tokens,
                cache_creation_input_tokens,
                cost_microdollars,
                ..
            }) = serde_json::from_str::<NormalizedAgentEvent>(&row.event_json)
            {
                events_by_session
                    .entry(row.session_id)
                    .or_default()
                    .push(PersistedUsageEvent {
                        created_at_ms,
                        input_tokens,
                        output_tokens,
                        cached_input_tokens: cached_input_tokens.unwrap_or(0),
                        cache_creation_input_tokens: cache_creation_input_tokens.unwrap_or(0),
                        cost_microdollars,
                    });
            }
        }

        let mut turns_by_session: HashMap<String, (u64, u64, u64)> = HashMap::new();
        for row in turn_rows {
            turns_by_session.insert(
                row.session_id,
                (
                    i64_to_u64(row.today_turns, "turn_counts.today_turns")?,
                    i64_to_u64(row.month_turns, "turn_counts.month_turns")?,
                    i64_to_u64(row.all_time_turns, "turn_counts.all_time_turns")?,
                ),
            );
        }

        let mut compactions_by_session: HashMap<String, u32> = HashMap::new();
        for row in compaction_rows {
            let count = u32::try_from(row.compaction_count).unwrap_or(u32::MAX);
            compactions_by_session.insert(row.session_id, count);
        }

        let mut result = Vec::with_capacity(sessions.len());
        for s in sessions {
            let (today_turns, month_turns, all_time_turns) = turns_by_session
                .get(&s.session_id)
                .copied()
                .unwrap_or((0, 0, 0));
            let compaction_count = compactions_by_session
                .get(&s.session_id)
                .copied()
                .unwrap_or(0);
            let events = events_by_session.remove(&s.session_id).unwrap_or_default();

            result.push(SessionUsageRowData {
                session_id: s.session_id,
                workspace_id: s.workspace_id,
                title: s.title,
                driver_id: s.driver_id,
                model_override: s.model_override,
                harness_name: s.harness_name,
                harness_role: s.harness_role,
                compaction_count,
                today_turns,
                month_turns,
                all_time_turns,
                events,
            });
        }

        Ok(result)
    }

    /// ストレージ単体でプロバイダ単価表を用いた使用量サマリを集計する。
    pub async fn summarize_usage(
        &self,
        today_start_ms: u64,
        month_start_ms: u64,
        workspace_id: Option<&str>,
        providers: &[ProviderPresetDescriptor],
    ) -> Result<StorageUsageSummary, StorageError> {
        let rows = self
            .collect_usage_data(today_start_ms, month_start_ms)
            .await?;

        let mut global = UsagePeriodSummary::default();
        let mut workspace = workspace_id.map(|_| UsagePeriodSummary::default());
        let mut sessions = Vec::with_capacity(rows.len());

        for row in rows {
            let pricing = row.model_override.as_deref().and_then(|raw| {
                let (pid, mid) = split_model_override(raw);
                lookup_model_pricing(providers, pid, mid)
            });

            let periods = aggregate_session_periods(&row, today_start_ms, month_start_ms, pricing);
            add_period_summary(&mut global, &periods);
            if let (Some(target_ws), Some(ws_bucket)) = (workspace_id, workspace.as_mut())
                && row.workspace_id == target_ws
            {
                add_period_summary(ws_bucket, &periods);
            }

            sessions.push(SessionPeriodUsage {
                session_id: row.session_id,
                workspace_id: row.workspace_id,
                title: row.title,
                driver_id: row.driver_id,
                model_override: row.model_override,
                harness_name: row.harness_name,
                harness_role: row.harness_role,
                compaction_count: row.compaction_count,
                periods,
            });
        }

        Ok(StorageUsageSummary {
            global,
            workspace,
            sessions,
        })
    }

    /// 指定期間 `[start_ms, end_ms]` と `tz_offset_minutes`（`-840..=840` クランプ）に基づき、
    /// ローカル時間/日付バケット × ワークスペース × ドライバー × モデル別に使用量を集計する。
    pub async fn query_usage_window_rows(
        &self,
        start_ms: u64,
        end_ms: u64,
        tz_offset_minutes: i32,
        granularity: UsageBucketGranularity,
    ) -> Result<UsageWindowQueryResult, StorageError> {
        if start_ms > end_ms {
            return Ok(UsageWindowQueryResult::default());
        }

        let start_i64 = u64_to_i64(start_ms, "start_ms")?;
        let end_i64 = u64_to_i64(end_ms, "end_ms")?;
        let clamped_tz = clamp_tz_offset_minutes(tz_offset_minutes);
        let offset_ms = i64::from(clamped_tz).saturating_mul(MS_PER_MINUTE_I64);
        let bucket_size_ms = u64_to_i64(granularity.bucket_size_ms(), "bucket_size_ms")?;

        let db_rows: Vec<UsageWindowBucketDbRow> = sqlx::query_as(
            "SELECT \
                CASE \
                    WHEN (e.created_at_ms - ?3) >= 0 THEN (e.created_at_ms - ?3) / ?4 \
                    ELSE ((e.created_at_ms - ?3) - ?4 + 1) / ?4 \
                END AS bucket_index, \
                s.workspace_id, \
                s.driver_id, \
                s.model_override, \
                s.harness_name, \
                s.harness_role, \
                COUNT(*) AS event_count, \
                TOTAL(MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.input_tokens') AS INTEGER), 0))) AS input_tokens, \
                TOTAL(MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.output_tokens') AS INTEGER), 0))) AS output_tokens, \
                TOTAL(MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.cached_input_tokens') AS INTEGER), 0))) AS cached_input_tokens, \
                TOTAL(MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.cache_creation_input_tokens') AS INTEGER), 0))) AS cache_creation_input_tokens, \
                TOTAL(CASE \
                    WHEN json_extract(e.event_json, '$.cost_microdollars') IS NOT NULL \
                    THEN MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.cost_microdollars') AS INTEGER), 0)) \
                    ELSE 0 \
                END) AS reported_cost_microdollars, \
                COALESCE(SUM(CASE \
                    WHEN json_extract(e.event_json, '$.cost_microdollars') IS NOT NULL THEN 1 ELSE 0 \
                END), 0) AS reported_cost_event_count, \
                TOTAL(CASE \
                    WHEN json_extract(e.event_json, '$.cost_microdollars') IS NULL \
                    THEN MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.input_tokens') AS INTEGER), 0)) \
                    ELSE 0 \
                END) AS unreported_input_tokens, \
                TOTAL(CASE \
                    WHEN json_extract(e.event_json, '$.cost_microdollars') IS NULL \
                    THEN MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.output_tokens') AS INTEGER), 0)) \
                    ELSE 0 \
                END) AS unreported_output_tokens, \
                TOTAL(CASE \
                    WHEN json_extract(e.event_json, '$.cost_microdollars') IS NULL \
                    THEN MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.cached_input_tokens') AS INTEGER), 0)) \
                    ELSE 0 \
                END) AS unreported_cached_input_tokens, \
                TOTAL(CASE \
                    WHEN json_extract(e.event_json, '$.cost_microdollars') IS NULL \
                    THEN MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.cache_creation_input_tokens') AS INTEGER), 0)) \
                    ELSE 0 \
                END) AS unreported_cache_creation_input_tokens \
             FROM session_events e \
             INNER JOIN sessions s ON s.session_id = e.session_id \
             WHERE e.event_kind = 'usage_reported' \
               AND e.created_at_ms >= ?1 \
               AND e.created_at_ms <= ?2 \
               AND s.driver_id != 'system' \
               AND json_valid(e.event_json) = 1 \
             GROUP BY \
                bucket_index, \
                s.workspace_id, \
                s.driver_id, \
                s.model_override, \
                s.harness_name, \
                s.harness_role \
             ORDER BY bucket_index ASC, s.driver_id ASC, s.model_override ASC",
        )
        .bind(start_i64)
        .bind(end_i64)
        .bind(offset_ms)
        .bind(bucket_size_ms)
        .fetch_all(&self.pool)
        .await?;

        let session_rows: Vec<UsageWindowSessionDbRow> = sqlx::query_as(
            "SELECT DISTINCT \
                s.session_id, \
                s.workspace_id, \
                s.driver_id, \
                s.model_override, \
                s.harness_name, \
                s.harness_role \
             FROM session_events e \
             INNER JOIN sessions s ON s.session_id = e.session_id \
             WHERE e.event_kind = 'usage_reported' \
               AND e.created_at_ms >= ?1 \
               AND e.created_at_ms <= ?2 \
               AND s.driver_id != 'system' \
               AND json_valid(e.event_json) = 1 \
             ORDER BY s.session_id ASC",
        )
        .bind(start_i64)
        .bind(end_i64)
        .fetch_all(&self.pool)
        .await?;

        let turn_count_raw: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) \
             FROM session_events e \
             INNER JOIN sessions s ON s.session_id = e.session_id \
             WHERE e.event_kind = 'turn_started' \
               AND e.created_at_ms >= ?1 \
               AND e.created_at_ms <= ?2 \
               AND s.driver_id != 'system'",
        )
        .bind(start_i64)
        .bind(end_i64)
        .fetch_one(&self.pool)
        .await?;

        let mut rows = Vec::with_capacity(db_rows.len());
        for row in db_rows {
            let bucket_start_i64 = row
                .bucket_index
                .saturating_mul(bucket_size_ms)
                .saturating_add(offset_ms);
            let bucket_start_ms = u64::try_from(bucket_start_i64).unwrap_or(0);
            rows.push(UsageWindowBucketRow {
                bucket_index: row.bucket_index,
                bucket_start_ms,
                workspace_id: row.workspace_id,
                driver_id: row.driver_id,
                model_override: row.model_override,
                harness_name: row.harness_name,
                harness_role: row.harness_role,
                event_count: i64_to_u64(row.event_count, "usage_window.event_count")?,
                input_tokens: f64_total_to_u64(row.input_tokens),
                output_tokens: f64_total_to_u64(row.output_tokens),
                cached_input_tokens: f64_total_to_u64(row.cached_input_tokens),
                cache_creation_input_tokens: f64_total_to_u64(row.cache_creation_input_tokens),
                reported_cost_microdollars: f64_total_to_u64(row.reported_cost_microdollars),
                reported_cost_event_count: i64_to_u64(
                    row.reported_cost_event_count,
                    "usage_window.reported_cost_event_count",
                )?,
                unreported_input_tokens: f64_total_to_u64(row.unreported_input_tokens),
                unreported_output_tokens: f64_total_to_u64(row.unreported_output_tokens),
                unreported_cached_input_tokens: f64_total_to_u64(
                    row.unreported_cached_input_tokens,
                ),
                unreported_cache_creation_input_tokens: f64_total_to_u64(
                    row.unreported_cache_creation_input_tokens,
                ),
            });
        }

        let sessions = session_rows
            .into_iter()
            .map(|s| UsageWindowSessionRef {
                session_id: s.session_id,
                workspace_id: s.workspace_id,
                driver_id: s.driver_id,
                model_override: s.model_override,
                harness_name: s.harness_name,
                harness_role: s.harness_role,
            })
            .collect();

        Ok(UsageWindowQueryResult {
            rows,
            sessions,
            turn_count: i64_to_u64(turn_count_raw, "usage_window.turn_count")?,
        })
    }

    /// ローリング期間 `[start_ms, end_ms]`（例: 5 時間 / 7 日間）のドライバー別消費量を集計する。
    pub async fn query_rolling_usage_by_driver(
        &self,
        start_ms: u64,
        end_ms: u64,
    ) -> Result<Vec<RollingDriverUsageRow>, StorageError> {
        if start_ms > end_ms {
            return Ok(Vec::new());
        }

        let start_i64 = u64_to_i64(start_ms, "rolling.start_ms")?;
        let end_i64 = u64_to_i64(end_ms, "rolling.end_ms")?;

        let usage_rows: Vec<RollingDriverUsageDbRow> = sqlx::query_as(
            "SELECT \
                s.driver_id, \
                COUNT(DISTINCT e.session_id) AS session_count, \
                COUNT(*) AS event_count, \
                TOTAL(MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.input_tokens') AS INTEGER), 0))) AS input_tokens, \
                TOTAL(MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.output_tokens') AS INTEGER), 0))) AS output_tokens, \
                TOTAL(MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.cached_input_tokens') AS INTEGER), 0))) AS cached_input_tokens, \
                TOTAL(MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.cache_creation_input_tokens') AS INTEGER), 0))) AS cache_creation_input_tokens, \
                TOTAL(CASE \
                    WHEN json_extract(e.event_json, '$.cost_microdollars') IS NOT NULL \
                    THEN MAX(0, COALESCE(CAST(json_extract(e.event_json, '$.cost_microdollars') AS INTEGER), 0)) \
                    ELSE 0 \
                END) AS reported_cost_microdollars, \
                MIN(e.created_at_ms) AS oldest_event_at_ms \
             FROM session_events e \
             INNER JOIN sessions s ON s.session_id = e.session_id \
             WHERE e.event_kind = 'usage_reported' \
               AND e.created_at_ms >= ?1 \
               AND e.created_at_ms <= ?2 \
               AND s.driver_id != 'system' \
               AND json_valid(e.event_json) = 1 \
             GROUP BY s.driver_id \
             ORDER BY s.driver_id ASC",
        )
        .bind(start_i64)
        .bind(end_i64)
        .fetch_all(&self.pool)
        .await?;

        let turn_rows: Vec<DriverTurnCountDbRow> = sqlx::query_as(
            "SELECT \
                s.driver_id, \
                COUNT(*) AS turn_count \
             FROM session_events e \
             INNER JOIN sessions s ON s.session_id = e.session_id \
             WHERE e.event_kind = 'turn_started' \
               AND e.created_at_ms >= ?1 \
               AND e.created_at_ms <= ?2 \
               AND s.driver_id != 'system' \
             GROUP BY s.driver_id",
        )
        .bind(start_i64)
        .bind(end_i64)
        .fetch_all(&self.pool)
        .await?;

        let mut turns_by_driver: HashMap<String, u64> = HashMap::with_capacity(turn_rows.len());
        for tr in turn_rows {
            turns_by_driver.insert(
                tr.driver_id,
                i64_to_u64(tr.turn_count, "rolling.turn_count")?,
            );
        }

        let mut result = Vec::with_capacity(usage_rows.len());
        for row in usage_rows {
            let turn_count = turns_by_driver.get(&row.driver_id).copied().unwrap_or(0);
            let oldest_event_at_ms = row
                .oldest_event_at_ms
                .map(|v| i64_to_u64(v, "rolling.oldest_event_at_ms"))
                .transpose()?;
            result.push(RollingDriverUsageRow {
                driver_id: row.driver_id,
                session_count: i64_to_u64(row.session_count, "rolling.session_count")?,
                event_count: i64_to_u64(row.event_count, "rolling.event_count")?,
                turn_count,
                input_tokens: f64_total_to_u64(row.input_tokens),
                output_tokens: f64_total_to_u64(row.output_tokens),
                cached_input_tokens: f64_total_to_u64(row.cached_input_tokens),
                cache_creation_input_tokens: f64_total_to_u64(row.cache_creation_input_tokens),
                reported_cost_microdollars: f64_total_to_u64(row.reported_cost_microdollars),
                oldest_event_at_ms,
            });
        }

        Ok(result)
    }
}
