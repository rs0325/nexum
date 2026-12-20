import type {
  SessionSummary,
  UsagePeriod,
  UsageQuotaWindow,
  UsageSummaryResult,
  WorkspaceRecord,
} from "@nexum/rpc-types";
import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { ModelIcon } from "../components/ModelIcon";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { safeRatio } from "../right-pane/UsageQuotaTab";
import { type ChartSeries, DailyLineChart, QuotaDonut, seriesBrand, TypeStackBar, usageLevel } from "./UsageCharts";
import "../views/remote-pwa.css";
import "./usage-modal.css";

/**
 * 使用量・上限モーダルの入力。
 * `sessions`・`contextUsedTokens`・`onOpenSession` は呼び出し元との後方互換のため受け付けるが使わない
 * （「上限」モードはコンテキスト枠を表示せず、ダッシュボードにはセッション単位の行がない）。
 */
export interface UsageModalProps {
  workspace: WorkspaceRecord | null;
  activeSessionId?: string | null;
  sessions?: SessionSummary[];
  contextUsedTokens?: number | null;
  rpc: RpcCaller;
  onClose: () => void;
  onOpenSession?: (sessionId: string, workspaceId: string) => void;
}

type DashboardPeriod = Extract<UsagePeriod, "24h" | "7d" | "30d" | "90d">;
type Mode = "cost" | "tokens" | "limits";
type Breakdown = "model" | "day";

const PERIODS: DashboardPeriod[] = ["24h", "7d", "30d", "90d"];
const MODES: { value: Mode; key: string }[] = [
  { value: "cost", key: "usageModal.tabCost" },
  { value: "tokens", key: "usageModal.tabTokens" },
  { value: "limits", key: "usageModal.tabLimits" },
];
const MICRO = 1_000_000;
const USAGE_CACHE_MAX_ENTRIES = 16;
const COLD_FOLLOWUP_DELAY_MS = 4_000;
const usd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" });
const usdSmall = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumFractionDigits: 4 });

const usageSummaryCache = new Map<string, UsageSummaryResult>();

function usageCacheKey(
  period: DashboardPeriod,
  tzOffsetMinutes: number,
  workspaceId?: string,
  activeSessionId?: string | null,
): string {
  return `${period}|${tzOffsetMinutes}|${workspaceId ?? ""}|${activeSessionId ?? ""}`;
}

function getCachedUsageSummary(key: string): UsageSummaryResult | null {
  const value = usageSummaryCache.get(key);
  if (value === undefined) return null;
  // 真の LRU として参照時に最新位置へ移動する。
  usageSummaryCache.delete(key);
  usageSummaryCache.set(key, value);
  return value;
}

function setCachedUsageSummary(key: string, result: UsageSummaryResult): void {
  if (usageSummaryCache.has(key)) {
    usageSummaryCache.delete(key);
  } else if (usageSummaryCache.size >= USAGE_CACHE_MAX_ENTRIES) {
    const oldestKey = usageSummaryCache.keys().next().value;
    if (oldestKey !== undefined) usageSummaryCache.delete(oldestKey);
  }
  usageSummaryCache.set(key, result);
}

/** テスト用: `UsageModal` のモジュール内 SWR キャッシュをクリアする。 */
export function clearUsageSummaryCache(): void {
  usageSummaryCache.clear();
}

/** マイクロドルを `$2,608.34` 形式へ整形する。0 より大きく 1 セント未満は 4 桁まで示す。 */
export function formatMicroUsd(micro: number): string {
  if (!Number.isFinite(micro)) return "$0.00";
  const value = micro / MICRO;
  return (value > 0 && value < 0.01 ? usdSmall : usd).format(value);
}

/** トークン数を有効 3 桁の `89.2B` / `251M` / `4.5K` 形式へ整形する。 */
export function formatCompact(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return "0";
  const units = ["", "K", "M", "B", "T"];
  let unit = Math.max(0, Math.min(units.length - 1, Math.floor(Math.log10(value) / 3)));
  let scaled = Number((value / 1000 ** unit).toPrecision(3));
  if (scaled >= 1000 && unit < units.length - 1) {
    unit += 1;
    scaled = Number((scaled / 1000).toPrecision(3));
  }
  return unit === 0 ? `${Math.round(value)}` : `${scaled}${units[unit]}`;
}

function percentText(ratio: number): string {
  return (safeRatio(ratio, 1) * 100).toFixed(1);
}

/** リセットまでの残り時間を `3日21時間` / `1時間11分` / `5分`（英語は `3d 21h` 等）で示す。過去なら `null`。 */
export function formatRemaining(ms: number, language: string): string | null {
  if (!Number.isFinite(ms) || ms <= 0) return null;
  const minutes = Math.ceil(ms / 60_000);
  const days = Math.floor(minutes / 1440);
  const hours = Math.floor((minutes % 1440) / 60);
  const rest = minutes % 60;
  const [d, h, m, sep] = language.startsWith("ja") ? ["日", "時間", "分", ""] : ["d", "h", "m", " "];
  if (days > 0) return `${days}${d}${sep}${hours}${h}`;
  if (hours > 0) return `${hours}${h}${sep}${rest}${m}`;
  return `${rest}${m}`;
}

function formatWindowValue(value: number, unit: string): string {
  if (unit === "microdollars") return formatMicroUsd(value);
  if (unit === "tokens") return formatCompact(value);
  return `${formatCompact(value)} ${unit}`;
}

/** 使用量ダッシュボード（コスト・トークン・上限）。`React.lazy` で遅延読み込みする前提で default export する。 */
export function UsageModal({ workspace, activeSessionId, rpc, onClose }: UsageModalProps) {
  const { t, i18n } = useTranslation();
  const workspaceId = workspace?.workspace_id;
  const [period, setPeriod] = useState<DashboardPeriod>("30d");
  const [mode, setMode] = useState<Mode>("cost");
  const [breakdown, setBreakdown] = useState<Breakdown>("model");
  const [summary, setSummary] = useState<UsageSummaryResult | null>(() =>
    getCachedUsageSummary(usageCacheKey("30d", new Date().getTimezoneOffset(), workspaceId, activeSessionId)),
  );
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const requestId = useRef(0);
  const prevScopeRef = useRef({ workspaceId, activeSessionId });
  const coldMountRef = useRef(summary === null);
  const followupScheduledRef = useRef(false);
  const followupTimerRef = useRef<number | null>(null);

  const load = useCallback(
    async (forceRefresh = false) => {
      const id = ++requestId.current;
      if (followupTimerRef.current !== null) {
        window.clearTimeout(followupTimerRef.current);
        followupTimerRef.current = null;
      }
      if (forceRefresh) {
        followupScheduledRef.current = true;
      }
      const tzOffsetMinutes = new Date().getTimezoneOffset();
      const cacheKey = usageCacheKey(period, tzOffsetMinutes, workspaceId, activeSessionId);
      const scopeChanged =
        prevScopeRef.current.workspaceId !== workspaceId || prevScopeRef.current.activeSessionId !== activeSessionId;
      if (scopeChanged) {
        prevScopeRef.current = { workspaceId, activeSessionId };
        const cached = getCachedUsageSummary(cacheKey);
        setSummary(cached);
        coldMountRef.current = cached === null;
        followupScheduledRef.current = forceRefresh;
      } else if (!forceRefresh) {
        const cached = getCachedUsageSummary(cacheKey);
        if (cached) {
          setSummary(cached);
        }
      }
      setLoading(true);
      setError(null);
      try {
        const result = await rpc("usage.summary", {
          period,
          tz_offset_minutes: tzOffsetMinutes,
          ...(workspaceId ? { workspace_id: workspaceId } : {}),
          ...(activeSessionId ? { session_id: activeSessionId } : {}),
          ...(forceRefresh ? { force_refresh: true } : {}),
        });
        if (id === requestId.current) {
          setCachedUsageSummary(cacheKey, result);
          setSummary(result);
          const needsWarmupFollowup =
            result.quota_windows.length === 0 ||
            result.quota_windows.some((item) => item.source_kind !== "official_telemetry");
          if (coldMountRef.current && !followupScheduledRef.current && followupTimerRef.current === null && needsWarmupFollowup) {
            followupTimerRef.current = window.setTimeout(() => {
              followupTimerRef.current = null;
              followupScheduledRef.current = true;
              void load(false);
            }, COLD_FOLLOWUP_DELAY_MS);
          }
        }
      } catch (err) {
        if (id === requestId.current) setError(formatUserErrorMessage(err));
      } finally {
        if (id === requestId.current) setLoading(false);
      }
    },
    [rpc, period, workspaceId, activeSessionId],
  );

  useEffect(() => {
    void load(false);
    return () => {
      requestId.current += 1;
      if (followupTimerRef.current !== null) {
        window.clearTimeout(followupTimerRef.current);
        followupTimerRef.current = null;
      }
    };
  }, [load]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  const title = t("usageModal.heading");

  return (
    <div className="rpwa-backdrop" onClick={onClose}>
      <section
        className="rpwa-modal nx-usage-dialog"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        aria-busy={loading}
        onClick={(event) => event.stopPropagation()}
      >
        <header className="nx-usage-header">
          <h2>{title}</h2>
          <div className="nx-usage-controls">
            {mode !== "limits" && (
              <div className="nx-usage-segment" role="group" aria-label={t("rightPane.usagePeriod")}>
                {PERIODS.map((value) => (
                  <button key={value} type="button" aria-pressed={period === value} onClick={() => setPeriod(value)}>
                    {t(`usageModal.period${value}`)}
                  </button>
                ))}
              </div>
            )}
            <div className="nx-usage-segment" role="group" aria-label={title}>
              {MODES.map((item) => (
                <button key={item.value} type="button" aria-pressed={mode === item.value} onClick={() => setMode(item.value)}>
                  {t(item.key)}
                </button>
              ))}
            </div>
            <button
              type="button"
              className={`icon-button ghost${loading ? " is-spinning" : ""}`}
              aria-label={t("rightPane.refresh")}
              title={t("rightPane.refresh")}
              disabled={loading}
              onClick={() => void load(true)}
            >
              <Icon name="refresh" />
            </button>
            <button type="button" className="icon-button ghost" aria-label={t("common.close")} onClick={onClose}>
              <Icon name="x" />
            </button>
          </div>
        </header>
        <div className="rpwa-modal-body">
          <div
            className="nx-usage-modal"
            data-usage-modal-root="true"
            data-mode={mode}
            data-refreshing={loading && summary !== null ? "true" : undefined}
          >
            {error && (
              <p className="nx-usage-error" role="alert">
                {error}
              </p>
            )}
            {summary === null && loading && !error && <UsageSkeleton mode={mode} />}
            {summary &&
              (mode === "limits" ? (
                <LimitsView
                  windows={summary.quota_windows.filter((item) => item.window_id !== "context_window")}
                  language={i18n.language}
                  now={summary.captured_at_ms || Date.now()}
                />
              ) : (
                <UsageView summary={summary} mode={mode} breakdown={breakdown} onBreakdown={setBreakdown} language={i18n.language} />
              ))}
          </div>
        </div>
      </section>
    </div>
  );
}

function UsageView({
  summary,
  mode,
  breakdown,
  onBreakdown,
  language,
}: {
  summary: UsageSummaryResult;
  mode: Exclude<Mode, "limits">;
  breakdown: Breakdown;
  onBreakdown: (value: Breakdown) => void;
  language: string;
}) {
  const { t } = useTranslation();
  const cost = mode === "cost";
  const totals = summary.window_totals;
  const metric = (item: { cost_microdollars: number; processed_tokens: number }) => (cost ? item.cost_microdollars : item.processed_tokens);
  const format = cost ? formatMicroUsd : formatCompact;
  const providers = [...summary.by_provider].sort((a, b) => metric(b) - metric(a));
  const models = [...summary.by_model].sort((a, b) => metric(b) - metric(a));
  const days = summary.daily_series;
  const dateFormat = new Intl.DateTimeFormat(language, { month: "short", day: "numeric" });
  const formatDate = (key: string) => {
    const [year, month, day] = key.split("-").map(Number);
    return Number.isFinite(year + month + day) ? dateFormat.format(new Date(year, month - 1, day)) : key;
  };
  const series: ChartSeries[] = providers.length
    ? providers.map((provider) => ({
        id: provider.provider_id,
        label: provider.display_name,
        values: days.map((day) => {
          const cell = day.providers.find((item) => item.provider_id === provider.provider_id);
          return cell ? metric(cell) : 0;
        }),
      }))
    : [
        {
          id: "total",
          label: t("usageModal.colTotal"),
          values: days.map((day) => (cost ? day.total_cost_microdollars : day.total_processed_tokens)),
        },
      ];
  const kpis = [
    { key: "usageModal.kpiProcessedTokens", value: formatCompact(totals.processed_tokens) },
    { key: "usageModal.kpiCachedInput", value: formatCompact(totals.cached_input_tokens) },
    { key: "usageModal.kpiUncachedInput", value: formatCompact(totals.uncached_input_tokens) },
    { key: "usageModal.kpiOutput", value: formatCompact(totals.output_tokens) },
    { key: "usageModal.kpiCacheSavings", value: formatMicroUsd(summary.cache_savings_microdollars), savings: true },
  ];

  return (
    <>
      <div className="nx-usage-top">
        <section className="nx-usage-hero" data-chart="hero">
          <p className="nx-usage-hero-value mono">{cost ? formatMicroUsd(totals.total_cost_microdollars) : formatCompact(totals.processed_tokens)}</p>
          <p className="nx-usage-hero-sub">
            {t("usageModal.sessionsCount", { count: totals.session_count })}
            {cost && (
              <>
                {" · "}
                <span title={t("usageModal.estimatedApiCostTooltip")}>
                  {t("usageModal.estimatedApiCost")} <span aria-hidden="true">ⓘ</span>
                </span>
              </>
            )}
          </p>
          <ul className="nx-usage-providers">
            {providers.map((provider) => (
              <li key={provider.provider_id} data-usage-provider={provider.provider_id} data-brand={seriesBrand(provider.provider_id)}>
                <div className="nx-usage-provider-main">
                  <i className="nx-usage-dot" />
                  <ModelIcon provider={provider.provider_id} driverId={provider.provider_id} size={16} />
                  <span className="nx-usage-provider-name">{provider.display_name}</span>
                  <span className="nx-usage-muted">{t("usageModal.sessionsCount", { count: provider.session_count })}</span>
                  <span className="nx-usage-provider-value mono">
                    {cost && !provider.pricing_known ? t("usageModal.pricingUnknown") : format(metric(provider))}
                  </span>
                </div>
                <span className="nx-usage-muted mono">
                  {cost
                    ? `${t("usageModal.providerCostShare", { percent: percentText(provider.cost_share_ratio) })} · ${formatCompact(provider.processed_tokens)} ${t("usageModal.tokensUnit")}`
                    : `${t("usageModal.providerTokenShare", { percent: percentText(provider.token_share_ratio) })} · ${provider.pricing_known ? formatMicroUsd(provider.cost_microdollars) : t("usageModal.pricingUnknown")}`}
                </span>
              </li>
            ))}
          </ul>
        </section>
        <DailyLineChart
          title={t(cost ? "usageModal.dailyCostTitle" : "usageModal.dailyTokensTitle")}
          dates={days.map((day) => day.date_key)}
          series={series}
          formatValue={(value) => (cost ? formatMicroUsd(value) : formatCompact(value))}
          formatDate={formatDate}
        />
      </div>

      <section className="nx-usage-totals">
        <h3 className="nx-usage-section-title">{t("usageModal.totalsHeading")}</h3>
        <dl className="nx-usage-kpis">
          {kpis.map((item) => (
            <div key={item.key} data-savings={item.savings ? "true" : undefined}>
              <dt>{t(item.key)}</dt>
              <dd className="mono">{item.value}</dd>
            </div>
          ))}
        </dl>
      </section>

      <TypeStackBar
        title={t(cost ? "usageModal.costByTypeTitle" : "usageModal.tokensByTypeTitle")}
        formatValue={format}
        segments={[
          { key: "new_input", label: t("usageModal.typeInput"), value: cost ? totals.input_cost_microdollars : totals.uncached_input_tokens },
          { key: "cached_read", label: t("usageModal.typeCacheRead"), value: cost ? totals.cache_read_cost_microdollars : totals.cached_input_tokens },
          { key: "cache_write", label: t("usageModal.typeCacheWrite"), value: cost ? totals.cache_write_cost_microdollars : totals.cache_creation_input_tokens },
          { key: "output", label: t("usageModal.typeOutput"), value: cost ? totals.output_cost_microdollars : totals.output_tokens },
        ]}
      />

      <section className="nx-usage-breakdown" data-breakdown={breakdown}>
        <div className="nx-usage-breakdown-head">
          <h3 className="nx-usage-section-title">{t("usageModal.breakdownHeading")}</h3>
          <div className="nx-usage-segment" role="group" aria-label={t("usageModal.breakdownHeading")}>
            {(["model", "day"] as const).map((value) => (
              <button key={value} type="button" aria-pressed={breakdown === value} onClick={() => onBreakdown(value)}>
                {t(value === "model" ? "usageModal.breakdownByModel" : "usageModal.breakdownByDay")}
              </button>
            ))}
          </div>
        </div>
        {(breakdown === "model" ? models.length : days.length) === 0 ? (
          <p className="nx-usage-empty">{t("usageModal.noBreakdownData")}</p>
        ) : breakdown === "model" ? (
          <table className="nx-usage-table">
            <thead>
              <tr>
                <th scope="col">{t("usageModal.colRank")}</th>
                <th scope="col">{t("usageModal.colModel")}</th>
                <th scope="col">{t("usageModal.colCost")}</th>
                <th scope="col">{t("usageModal.colShare")}</th>
                <th scope="col">{t("usageModal.colTokens")}</th>
              </tr>
            </thead>
            <tbody>
              {models.map((model, index) => {
                const share = cost ? model.cost_share_ratio : model.token_share_ratio;
                const topShare = cost ? models[0].cost_share_ratio : models[0].token_share_ratio;
                return (
                  <tr key={`${model.provider_id}/${model.model_id}`} data-usage-model={model.model_id} data-brand={seriesBrand(model.provider_id)}>
                    <td className="nx-usage-muted">{index + 1}</td>
                    <td>
                      <span className="nx-usage-model">
                        <ModelIcon model={model.model_id} provider={model.provider_id} size={14} />
                        {model.model_display_name}
                      </span>
                      <span className="nx-usage-model-bar" style={{ width: `${safeRatio(share, topShare) * 100}%` }} />
                    </td>
                    <td className="mono">{model.pricing_known ? formatMicroUsd(model.cost_microdollars) : t("usageModal.pricingUnknown")}</td>
                    <td className="mono nx-usage-muted">{percentText(share)}%</td>
                    <td className="mono nx-usage-muted">{formatCompact(model.processed_tokens)}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        ) : (
          <table className="nx-usage-table">
            <thead>
              <tr>
                <th scope="col">{t("usageModal.colDay")}</th>
                {providers.map((provider) => (
                  <th key={provider.provider_id} scope="col">
                    {provider.display_name}
                  </th>
                ))}
                <th scope="col">{t("usageModal.colTotal")}</th>
                <th scope="col">{t(cost ? "usageModal.colTokens" : "usageModal.colCost")}</th>
              </tr>
            </thead>
            <tbody>
              {[...days].reverse().map((day) => (
                <tr key={day.date_key} data-usage-day={day.date_key}>
                  <th scope="row">{formatDate(day.date_key)}</th>
                  {providers.map((provider) => {
                    const cell = day.providers.find((item) => item.provider_id === provider.provider_id);
                    const value = cell ? metric(cell) : 0;
                    return (
                      <td key={provider.provider_id} className="mono nx-usage-muted">
                        {value > 0 ? format(value) : "—"}
                      </td>
                    );
                  })}
                  <td className="mono nx-usage-strong">{format(cost ? day.total_cost_microdollars : day.total_processed_tokens)}</td>
                  <td className="mono nx-usage-muted">
                    {cost ? formatCompact(day.total_processed_tokens) : formatMicroUsd(day.total_cost_microdollars)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </section>
    </>
  );
}

const clampPercent = (value: number) => Math.max(0, Math.min(100, value));

/**
 * 上限枠の使用率 %（0..100）。公式実測の `used_percent` → `remaining_percent` → `exact_limit` の
 * `used / limit` の順に採用し、公式上限が不明な観測枠（`observed_window_only`）は偽の % を捏造せず `null` を返す。
 */
export function quotaUsedPercent(item: UsageQuotaWindow): number | null {
  if (item.used_percent !== undefined && Number.isFinite(item.used_percent)) {
    return clampPercent(item.used_percent);
  }
  if (item.remaining_percent !== undefined && Number.isFinite(item.remaining_percent)) {
    return clampPercent(100 - item.remaining_percent);
  }
  if (
    item.measure_kind === "exact_limit" &&
    item.limit_value !== undefined &&
    Number.isFinite(item.limit_value) &&
    item.limit_value > 0
  ) {
    return clampPercent(safeRatio(item.used_value, item.limit_value) * 100);
  }
  return null;
}

function LimitsView({ windows, language, now }: { windows: UsageQuotaWindow[]; language: string; now: number }) {
  const { t } = useTranslation();
  if (windows.length === 0) return <p className="nx-usage-empty">{t("usageModal.noQuotaWindows")}</p>;
  const groups = new Map<string, UsageQuotaWindow[]>();
  for (const item of windows) groups.set(item.provider_id, [...(groups.get(item.provider_id) ?? []), item]);

  return (
    <div className="nx-usage-limits">
      {[...groups].map(([providerId, items]) => (
        <section key={providerId} className="nx-usage-limit-provider" data-usage-provider={providerId} data-brand={seriesBrand(providerId)}>
          <h3>
            <ModelIcon provider={providerId} driverId={providerId} size={16} />
            {items[0].provider_display_name}
          </h3>
          <div className="nx-usage-limit-grid">
            {(() => {
              const keyCounts = new Map<string, number>();
              return items.map((item) => {
                const count = (keyCounts.get(item.window_id) ?? 0) + 1;
                keyCounts.set(item.window_id, count);
                const itemKey = count > 1 ? `${item.window_id}#${count}` : item.window_id;
                const percent = quotaUsedPercent(item);
                const roundedUsed = percent === null ? null : Math.round(percent);
                const roundedRemaining = roundedUsed === null ? null : Math.max(0, Math.min(100, 100 - roundedUsed));
                const caption =
                  item.source_kind === "official_telemetry"
                    ? t("usageModal.officialTelemetryNote")
                    : item.measure_kind === "exact_limit" && item.limit_value !== undefined && Number.isFinite(item.limit_value)
                      ? `${formatWindowValue(item.used_value, item.value_unit)} / ${formatWindowValue(item.limit_value, item.value_unit)}`
                      : percent !== null
                        ? t("usageModal.officialTelemetryNote")
                        : t("usageModal.observedWindowNote");
                const remaining = item.resets_at_ms !== undefined ? formatRemaining(item.resets_at_ms - now, language) : null;
                return (
                  <article
                    key={itemKey}
                    className="nx-usage-limit"
                    data-usage-window={item.window_id}
                    data-measure={item.measure_kind}
                  >
                    <QuotaDonut
                      label={item.window_label}
                      ratio={percent === null ? null : percent / 100}
                      level={percent === null ? undefined : usageLevel(percent)}
                      center={roundedUsed === null ? formatWindowValue(item.used_value, item.value_unit) : `${roundedUsed}%`}
                      sub={percent !== null ? t("usageModal.usedLabel") : item.value_unit === "tokens" ? t("usageModal.tokensUnit") : ""}
                    />
                    <div className="nx-usage-limit-text">
                      <strong title={item.window_label}>{item.window_label}</strong>
                      {roundedUsed !== null && roundedRemaining !== null && (
                        <span className="mono nx-usage-muted">
                          {t("usageModal.quotaPercentSummary", {
                            used: roundedUsed,
                            remaining: roundedRemaining,
                            defaultValue: `${roundedUsed}% 使用中 · 残り ${roundedRemaining}%`,
                          })}
                        </span>
                      )}
                      <span className="mono nx-usage-muted">{caption}</span>
                      {remaining && <span className="nx-usage-muted">↻ {t("usageModal.resetsIn", { time: remaining })}</span>}
                    </div>
                  </article>
                );
              });
            })()}
          </div>
        </section>
      ))}
    </div>
  );
}

function UsageSkeleton({ mode }: { mode: Mode }) {
  if (mode === "limits") {
    return (
      <div className="nx-usage-skeleton" data-usage-skeleton="true" aria-busy="true">
        <div className="nx-usage-skel-heading" />
        <div className="nx-usage-limit-grid">
          {[0, 1, 2, 3].map((idx) => (
            <div key={idx} className="nx-usage-skel-limit">
              <div className="nx-usage-skel-donut" />
              <div className="nx-usage-skel-lines">
                <div className="nx-usage-skel-line is-wide" />
                <div className="nx-usage-skel-line" />
                <div className="nx-usage-skel-line is-short" />
              </div>
            </div>
          ))}
        </div>
      </div>
    );
  }

  return (
    <div className="nx-usage-skeleton" data-usage-skeleton="true" aria-busy="true">
      <div className="nx-usage-top">
        <div className="nx-usage-skel-hero">
          <div className="nx-usage-skel-value" />
          <div className="nx-usage-skel-line is-short" />
          <div className="nx-usage-skel-row" />
          <div className="nx-usage-skel-row" />
        </div>
        <div className="nx-usage-skel-chart" />
      </div>
      <div className="nx-usage-kpis">
        {[0, 1, 2, 3, 4].map((idx) => (
          <div key={idx} className="nx-usage-skel-card" />
        ))}
      </div>
      <div className="nx-usage-skel-table">
        {[0, 1, 2, 3].map((idx) => (
          <div key={idx} className="nx-usage-skel-row" />
        ))}
      </div>
    </div>
  );
}

export default UsageModal;
