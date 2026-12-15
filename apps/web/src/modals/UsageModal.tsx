import type {
  SessionSummary,
  UsagePeriod,
  UsageQuotaWindow,
  UsageSummaryResult,
  WorkspaceRecord,
} from "@nexum/rpc-types";
import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon, ModelIcon } from "../components/icons";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { safeRatio } from "../right-pane/UsageQuotaTab";
import { type ChartSeries, DailyLineChart, QuotaDonut, seriesBrand, TypeStackBar, usageLevel } from "./UsageCharts";
import {
  getLimitTokens,
  isUsageLimitWindow,
  resetUsageLimits,
  setLimitTokens,
  USAGE_LIMIT_WINDOWS,
  type UsageLimits,
  type UsageLimitWindow,
  useUsageLimits,
} from "./usageLimitsStore";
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
const usd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" });
const usdSmall = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumFractionDigits: 4 });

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
  const [period, setPeriod] = useState<DashboardPeriod>("30d");
  const [mode, setMode] = useState<Mode>("cost");
  const [breakdown, setBreakdown] = useState<Breakdown>("model");
  const [summary, setSummary] = useState<UsageSummaryResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const requestId = useRef(0);
  const workspaceId = workspace?.workspace_id;

  const load = useCallback(async () => {
    const id = ++requestId.current;
    setLoading(true);
    setError(null);
    try {
      const result = await rpc("usage.summary", {
        period,
        tz_offset_minutes: new Date().getTimezoneOffset(),
        ...(workspaceId ? { workspace_id: workspaceId } : {}),
        ...(activeSessionId ? { session_id: activeSessionId } : {}),
      });
      if (id === requestId.current) setSummary(result);
    } catch (err) {
      if (id === requestId.current) setError(formatUserErrorMessage(err));
    } finally {
      if (id === requestId.current) setLoading(false);
    }
  }, [rpc, period, workspaceId, activeSessionId]);

  useEffect(() => {
    void load();
    return () => {
      requestId.current += 1;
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
              className="icon-button ghost"
              aria-label={t("rightPane.refresh")}
              title={t("rightPane.refresh")}
              disabled={loading}
              onClick={() => void load()}
            >
              <Icon name="refresh" />
            </button>
            <button type="button" className="icon-button ghost" aria-label={t("common.close")} onClick={onClose}>
              <Icon name="x" />
            </button>
          </div>
        </header>
        <div className="rpwa-modal-body">
          <div className="nx-usage-modal" data-usage-modal-root="true" data-mode={mode}>
            {error && (
              <p className="nx-usage-error" role="alert">
                {error}
              </p>
            )}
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

/** 公式の使用率が無い定額 CLI 実測枠のうち、目安上限で使用率を推定する枠の ID。対象外は `null`。 */
function estimatedWindowOf(item: UsageQuotaWindow): UsageLimitWindow | null {
  const hasOfficialPercent = item.used_percent !== undefined && Number.isFinite(item.used_percent);
  return item.measure_kind === "observed_window_only" && !hasOfficialPercent && isUsageLimitWindow(item.window_id)
    ? item.window_id
    : null;
}

/**
 * 上限枠の使用率 %（0..100）。公式実測の `used_percent` → `exact_limit` の残り % → `used / limit` →
 * 定額 CLI 実測枠（`5h` / `weekly`）の目安上限の順に採用し、いずれも使えない枠は `null`。
 */
export function quotaUsedPercent(item: UsageQuotaWindow, limits: UsageLimits): number | null {
  if (item.used_percent !== undefined && Number.isFinite(item.used_percent)) return clampPercent(item.used_percent);
  if (item.measure_kind === "exact_limit") {
    if (item.remaining_percent !== undefined && Number.isFinite(item.remaining_percent)) {
      return clampPercent(100 - item.remaining_percent);
    }
    return item.limit_value !== undefined && Number.isFinite(item.limit_value) && item.limit_value > 0
      ? safeRatio(item.used_value, item.limit_value) * 100
      : null;
  }
  const limitWindow = estimatedWindowOf(item);
  return limitWindow ? safeRatio(item.used_value, getLimitTokens(item.provider_id, limitWindow, limits)) * 100 : null;
}

function LimitsView({ windows, language, now }: { windows: UsageQuotaWindow[]; language: string; now: number }) {
  const { t } = useTranslation();
  const limits = useUsageLimits();
  const [editing, setEditing] = useState(false);
  if (windows.length === 0) return <p className="nx-usage-empty">{t("usageModal.noQuotaWindows")}</p>;
  const groups = new Map<string, UsageQuotaWindow[]>();
  for (const item of windows) groups.set(item.provider_id, [...(groups.get(item.provider_id) ?? []), item]);
  const editable = [...groups].filter(([, items]) => items.some((item) => estimatedWindowOf(item) !== null));

  return (
    <div className="nx-usage-limits">
      {editable.length > 0 && (
        <div className="nx-usage-limits-toolbar">
          <button type="button" className="button" aria-expanded={editing} onClick={() => setEditing(!editing)}>
            <Icon name={editing ? "x" : "settings"} />
            {t("usageModal.editLimits")}
          </button>
        </div>
      )}
      {editing && editable.length > 0 && (
        <section className="nx-usage-limits-editor" aria-label={t("usageModal.limitsEditorTitle")}>
          <h3 className="nx-usage-section-title">{t("usageModal.limitsEditorTitle")}</h3>
          {editable.map(([providerId, items]) => (
            <ProviderLimitsForm key={providerId} providerId={providerId} name={items[0].provider_display_name} limits={limits} />
          ))}
        </section>
      )}
      {[...groups].map(([providerId, items]) => (
        <section key={providerId} className="nx-usage-limit-provider" data-usage-provider={providerId} data-brand={seriesBrand(providerId)}>
          <h3>
            <ModelIcon provider={providerId} driverId={providerId} size={16} />
            {items[0].provider_display_name}
          </h3>
          <div className="nx-usage-limit-grid">
            {items.map((item) => {
              const percent = quotaUsedPercent(item, limits);
              const estimated = estimatedWindowOf(item);
              const caption =
                item.source_kind === "official_telemetry"
                  ? t("usageModal.officialTelemetryNote")
                  : item.measure_kind === "exact_limit" && item.limit_value !== undefined && Number.isFinite(item.limit_value)
                    ? `${formatWindowValue(item.used_value, item.value_unit)} / ${formatWindowValue(item.limit_value, item.value_unit)}`
                    : estimated
                      ? `${formatCompact(item.used_value)} / ${formatCompact(getLimitTokens(item.provider_id, estimated, limits))}`
                      : item.measure_kind === "exact_limit" && percent !== null
                        ? t("usageModal.officialTelemetryNote")
                        : t("usageModal.observedWindowNote");
              const remaining = item.resets_at_ms ? formatRemaining(item.resets_at_ms - now, language) : null;
              return (
                <article
                  key={item.window_id}
                  className="nx-usage-limit"
                  data-usage-window={item.window_id}
                  data-measure={item.measure_kind}
                  data-estimated={estimated ? "true" : undefined}
                >
                  <QuotaDonut
                    label={item.window_label}
                    ratio={percent === null ? null : percent / 100}
                    level={percent === null ? undefined : usageLevel(percent)}
                    center={percent === null ? formatWindowValue(item.used_value, item.value_unit) : `${Math.round(percent)}%`}
                    sub={percent !== null ? t("usageModal.usedLabel") : item.value_unit === "tokens" ? t("usageModal.tokensUnit") : ""}
                  />
                  <div className="nx-usage-limit-text">
                    <strong>{item.window_label}</strong>
                    <span className="mono nx-usage-muted">{caption}</span>
                    {estimated && <span className="nx-usage-muted nx-usage-limit-note">{t("usageModal.estimatedLimitNote")}</span>}
                    {remaining && <span className="nx-usage-muted">↻ {t("usageModal.resetsIn", { time: remaining })}</span>}
                  </div>
                </article>
              );
            })}
          </div>
        </section>
      ))}
    </div>
  );
}

const LIMIT_LABEL_KEYS: Record<UsageLimitWindow, string> = {
  "5h": "usageModal.limitTokens5h",
  weekly: "usageModal.limitTokensWeekly",
};

/** 1 プロバイダー分の 5h / 週間の目安上限トークン数の編集フォーム。 */
function ProviderLimitsForm({ providerId, name, limits }: { providerId: string; name: string; limits: UsageLimits }) {
  const { t } = useTranslation();
  const limit5h = getLimitTokens(providerId, "5h", limits);
  const limitWeekly = getLimitTokens(providerId, "weekly", limits);
  const [draft, setDraft] = useState<Record<UsageLimitWindow, string>>({ "5h": String(limit5h), weekly: String(limitWeekly) });

  useEffect(() => {
    setDraft({ "5h": String(limit5h), weekly: String(limitWeekly) });
  }, [limit5h, limitWeekly]);

  const parsePositiveInt = (raw: string): number | null => {
    const trimmed = raw.trim();
    if (!trimmed) return null;
    const num = Number(trimmed);
    if (!Number.isFinite(num)) return null;
    const rounded = Math.round(num);
    return rounded >= 1 && rounded <= Number.MAX_SAFE_INTEGER ? rounded : null;
  };

  const save = (event: FormEvent) => {
    event.preventDefault();
    const parsed = {} as Record<UsageLimitWindow, number>;
    for (const id of USAGE_LIMIT_WINDOWS) {
      const value = parsePositiveInt(draft[id]);
      if (value === null) return;
      parsed[id] = value;
    }
    for (const id of USAGE_LIMIT_WINDOWS) setLimitTokens(providerId, id, parsed[id]);
    setDraft({ "5h": String(parsed["5h"]), weekly: String(parsed.weekly) });
  };
  const reset = () => {
    resetUsageLimits(providerId);
    setDraft({ "5h": String(getLimitTokens(providerId, "5h", {})), weekly: String(getLimitTokens(providerId, "weekly", {})) });
  };

  return (
    <form className="nx-usage-limits-form" data-usage-limits-provider={providerId} onSubmit={save}>
      <fieldset>
        <legend>
          <ModelIcon provider={providerId} driverId={providerId} size={14} />
          {name}
        </legend>
        {USAGE_LIMIT_WINDOWS.map((id) => (
          <label key={id}>
            <span>{t(LIMIT_LABEL_KEYS[id])}</span>
            <input
              className="mono"
              type="number"
              min={1}
              step={1}
              required
              value={draft[id]}
              onChange={(event) => setDraft({ ...draft, [id]: event.target.value })}
            />
          </label>
        ))}
        <div className="nx-usage-limits-actions">
          <button type="button" className="button" onClick={reset}>
            {t("usageModal.resetLimits")}
          </button>
          <button type="submit" className="button primary">
            {t("usageModal.saveLimits")}
          </button>
        </div>
      </fieldset>
    </form>
  );
}

export default UsageModal;
