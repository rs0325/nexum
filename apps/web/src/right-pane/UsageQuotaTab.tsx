import type {
  BudgetGaugeItem,
  QuotaNoteKind,
  SessionSummary,
  UsageMetricsBucket,
  UsagePeriodSummary,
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
import {
  computeContextUsagePercent,
  formatCompactTokenCount,
  formatSessionModelEffort,
  resolveContextWindowTokens,
} from "../model-meta/modelMeta";
import { InspectorError, InspectorSection } from "./InspectorSection";

type UsagePeriod = keyof UsagePeriodSummary;
type UsageScope = "session" | "workspace" | "global";
type GaugeLevel = "ok" | "warn" | "over";

const PERIODS: { value: UsagePeriod; key: string }[] = [
  { value: "today", key: "rightPane.usageToday" },
  { value: "this_month", key: "rightPane.usageMonth" },
  { value: "all_time", key: "rightPane.usageAllTime" },
];

const SCOPES: { value: UsageScope; key: string }[] = [
  { value: "session", key: "rightPane.usageScopeSession" },
  { value: "workspace", key: "rightPane.usageScopeWorkspace" },
  { value: "global", key: "rightPane.usageScopeGlobal" },
];

const TOKEN_SEGMENTS = [
  { key: "new_input", field: "input_tokens", label: "usageModal.newInput" },
  { key: "cached_read", field: "cached_input_tokens", label: "usageModal.cachedRead" },
  { key: "cache_write", field: "cache_creation_input_tokens", label: "usageModal.cacheWrite" },
  { key: "output", field: "output_tokens", label: "usageModal.output" },
] as const;

const QUOTA_NOTE_DEFAULTS: Record<QuotaNoteKind, string> = {
  harness_budgeted: "内蔵ハーネスの Policy & Budget で上限を管理しています。",
  api_pay_as_you_go: "API 従量課金です。金額は単価表に基づく推定値です。",
  plan_cli_managed: "定額プラン CLI です。対応プロバイダーでは公式テレメトリの利用率 % を表示し、未取得時は観測トークン数を表示します。",
  local_free: "ローカルモデルのため課金は発生しません。",
};

const RING_RADIUS = 26;
const RING_CIRCUMFERENCE = 2 * Math.PI * RING_RADIUS;

/** ローカル時刻の今日 0 時と今月 1 日 0 時（epoch ミリ秒）。 */
export function periodStarts(now: Date): { today_start_ms: number; month_start_ms: number } {
  return {
    today_start_ms: new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime(),
    month_start_ms: new Date(now.getFullYear(), now.getMonth(), 1).getTime(),
  };
}

/** 予算ゲージの段階。80% 以上で `warn`、100% 以上で `over`。 */
export function gaugeLevel(ratio: number): GaugeLevel {
  return ratio >= 1 ? "over" : ratio >= 0.8 ? "warn" : "ok";
}

/** コンテキスト使用率の段階。75% 以上で `warn`、90% 以上で `over`。 */
export function contextLevel(percent: number): GaugeLevel {
  return percent >= 90 ? "over" : percent >= 75 ? "warn" : "ok";
}

/** 新規入力・キャッシュ読取・キャッシュ書込・出力の合計トークン数。 */
export function totalTokens(metrics: UsageMetricsBucket): number {
  return metrics.input_tokens + metrics.cached_input_tokens + metrics.cache_creation_input_tokens + metrics.output_tokens;
}

/** 入力側トークンに占めるキャッシュ読取の比率（0..1）。入力側が 0 のときは `null`。 */
export function cacheHitRate(metrics: UsageMetricsBucket): number | null {
  const inputSide = metrics.input_tokens + metrics.cached_input_tokens + metrics.cache_creation_input_tokens;
  return inputSide > 0 ? metrics.cached_input_tokens / inputSide : null;
}

/** `value / max` を 0..1 に収める。`max` が 0 以下・非有限のときは 0。 */
export function safeRatio(value: number, max: number): number {
  if (!Number.isFinite(value) || !Number.isFinite(max) || max <= 0) return 0;
  return Math.min(1, Math.max(0, value / max));
}

function formatUsd(value: number): string {
  return `$${value.toFixed(value > 0 && value < 0.01 ? 4 : 2)}`;
}

function compactWindowPercent(item: UsageQuotaWindow): number | null {
  if (item.used_percent !== undefined && Number.isFinite(item.used_percent)) {
    return Math.max(0, Math.min(100, item.used_percent));
  }
  if (item.remaining_percent !== undefined && Number.isFinite(item.remaining_percent)) {
    return Math.max(0, Math.min(100, 100 - item.remaining_percent));
  }
  if (
    item.measure_kind === "exact_limit" &&
    item.limit_value !== undefined &&
    Number.isFinite(item.limit_value) &&
    item.limit_value > 0
  ) {
    return safeRatio(item.used_value, item.limit_value) * 100;
  }
  return null;
}

function compactResetTime(ms: number, language: string): string | null {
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

/** 円弧で比率を示すリングゲージ。`ratio` は 1 を超えてもよく、円弧は 100% で頭打ちにする。 */
export function RingGauge({
  label,
  ratio,
  level = "ok",
  center,
  detail,
}: {
  label: string;
  ratio: number;
  level?: GaugeLevel;
  center: string;
  detail?: string;
}) {
  const filled = RING_CIRCUMFERENCE * safeRatio(ratio, 1);
  return (
    <div
      className="nx-usage-gauge"
      data-level={level}
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(ratio * 100)}
    >
      <svg viewBox="0 0 64 64" className="nx-usage-ring" aria-hidden="true">
        <circle className="nx-usage-ring-track" cx="32" cy="32" r={RING_RADIUS} />
        <circle
          className="nx-usage-ring-value"
          cx="32"
          cy="32"
          r={RING_RADIUS}
          strokeDasharray={`${filled} ${RING_CIRCUMFERENCE}`}
          transform="rotate(-90 32 32)"
        />
        <text x="32" y="36" textAnchor="middle" className="nx-usage-ring-text">
          {center}
        </text>
      </svg>
      <span className="nx-usage-gauge-label">{label}</span>
      {detail && <span className="nx-usage-gauge-detail mono">{detail}</span>}
    </div>
  );
}

/** ① トークン構成比の横積層バーと凡例、キャッシュ有効率のリング。 */
export function TokenBreakdownChart({ metrics }: { metrics: UsageMetricsBucket }) {
  const { t } = useTranslation();
  const total = totalTokens(metrics);
  const hitRate = cacheHitRate(metrics);
  let offset = 0;
  const segments = TOKEN_SEGMENTS.map((segment) => {
    const value = metrics[segment.field];
    const width = safeRatio(value, total) * 100;
    const item = { ...segment, value, x: offset, width };
    offset += width;
    return item;
  });
  return (
    <div className="nx-usage-breakdown" data-chart="breakdown">
      <div className="nx-usage-breakdown-bar">
        <svg viewBox="0 0 100 10" preserveAspectRatio="none" className="nx-usage-stack" role="img" aria-label={t("usageModal.tokenBreakdown")}>
          <rect className="nx-usage-track" x="0" y="0" width="100" height="10" />
          {segments.map(
            (segment) =>
              segment.width > 0 && (
                <rect key={segment.key} data-segment={segment.key} x={segment.x} y="0" width={segment.width} height="10">
                  <title>{`${t(segment.label)}: ${segment.value}`}</title>
                </rect>
              ),
          )}
        </svg>
        <ul className="nx-usage-legend">
          {segments.map((segment) => (
            <li key={segment.key}>
              <span className="nx-usage-swatch" data-segment={segment.key} />
              <span>{t(segment.label)}</span>
              <span className="mono">
                {formatCompactTokenCount(segment.value)} · {Math.round(segment.width)}%
              </span>
            </li>
          ))}
        </ul>
      </div>
      <RingGauge
        label={t("usageModal.cacheHitRate")}
        ratio={hitRate ?? 0}
        center={hitRate === null ? "—" : `${Math.round(hitRate * 100)}%`}
      />
    </div>
  );
}

/** ② 今日・今月・累計の合計トークン縦棒グラフ。全期間 0 でも高さ 0 の棒で安全に描画する。 */
export function PeriodComparisonChart({ summary }: { summary: UsagePeriodSummary }) {
  const { t } = useTranslation();
  const values = PERIODS.map((period) => ({ ...period, metrics: summary[period.value] }));
  const max = Math.max(0, ...values.map((item) => totalTokens(item.metrics)));
  const chartTop = 16;
  const chartHeight = 96;
  return (
    <svg viewBox="0 0 300 140" className="nx-usage-columns" role="img" aria-label={t("usageModal.periodComparison")} data-chart="periods">
      {[0, 0.5, 1].map((line) => (
        <line key={line} className="nx-usage-grid" x1="0" x2="300" y1={chartTop + chartHeight * (1 - line)} y2={chartTop + chartHeight * (1 - line)} />
      ))}
      {values.map((item, index) => {
        const total = totalTokens(item.metrics);
        const height = chartHeight * safeRatio(total, max);
        const x = 30 + index * 90;
        const y = chartTop + chartHeight - height;
        return (
          <g key={item.value} data-period={item.value}>
            <rect className="nx-usage-column" x={x} y={y} width="60" height={height}>
              <title>{`${t(item.key)}: ${total}`}</title>
            </rect>
            <text className="nx-usage-chart-value" x={x + 30} y={y - 4} textAnchor="middle">
              {formatCompactTokenCount(total)}
            </text>
            <text className="nx-usage-chart-label" x={x + 30} y="126" textAnchor="middle">
              {t(item.key)}
            </text>
            <text className="nx-usage-chart-sub" x={x + 30} y="138" textAnchor="middle">
              {formatUsd(item.metrics.estimated_cost_usd)}
            </text>
          </g>
        );
      })}
    </svg>
  );
}

/** ③ アクティブセッションのコンテキストウィンドウ使用率。上限が不明なら `%` を出さず使用量だけを示す。 */
function ContextGauge({
  usedTokens,
  model,
  driverId,
}: {
  usedTokens?: number | null;
  model?: string | null;
  driverId?: string | null;
}) {
  const { t } = useTranslation();
  const limit = resolveContextWindowTokens(model, driverId);
  const percent = computeContextUsagePercent(usedTokens, limit);
  if (typeof usedTokens !== "number" || !Number.isFinite(usedTokens) || usedTokens <= 0) {
    return (
      <p className="nx-ri-empty" data-context="unavailable">
        {t("usageModal.contextUnavailable", { defaultValue: "コンテキスト使用量はまだ取得できません。" })}
      </p>
    );
  }
  if (percent === null || limit === null) {
    return (
      <p className="nx-ri-row-sub mono" data-context="unknown-limit">
        {t("usageModal.contextGauge")} {formatCompactTokenCount(usedTokens)} tok
      </p>
    );
  }
  return (
    <RingGauge
      label={t("usageModal.contextGauge")}
      ratio={percent / 100}
      level={contextLevel(percent)}
      center={`${Math.round(percent)}%`}
      detail={`${formatCompactTokenCount(usedTokens)} / ${formatCompactTokenCount(limit)}`}
    />
  );
}

function BudgetRing({ title, item, format }: { title: string; item: BudgetGaugeItem; format: (value: number) => string }) {
  const { t } = useTranslation();
  return (
    <RingGauge
      label={title}
      ratio={item.ratio}
      level={gaugeLevel(item.ratio)}
      center={`${Math.round(item.ratio * 100)}%`}
      detail={`${format(item.used)} / ${format(item.limit)} · ${t("rightPane.usageBudgetRemaining", {
        remaining: format(Math.max(0, item.remaining)),
      })}`}
    />
  );
}

/**
 * `usage.summary` の使用量をスコープ・期間別に純 SVG グラフで可視化する `UsageModal` の本体。
 * `sessions` はセッション別内訳のモデル・Effort 解決、`contextUsedTokens` は直近ターンのコンテキスト占有量
 * （未取得なら省略）、`onOpenSession` はセッション行クリック時の遷移先。
 */
export function UsageQuotaTab({
  workspace,
  activeSessionId,
  rpc,
  sessions = [],
  contextUsedTokens,
  onOpenSession,
}: {
  workspace: WorkspaceRecord | null;
  activeSessionId?: string | null;
  rpc: RpcCaller;
  sessions?: SessionSummary[];
  contextUsedTokens?: number | null;
  onOpenSession?: (sessionId: string, workspaceId: string) => void;
}) {
  const { t, i18n } = useTranslation();
  const [period, setPeriod] = useState<UsagePeriod>("today");
  const [selectedScope, setScope] = useState<UsageScope>("session");
  const [summary, setSummary] = useState<UsageSummaryResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const requestId = useRef(0);
  const workspaceId = workspace?.workspace_id;
  const prevWorkspaceId = useRef(workspaceId);
  const prevSessionId = useRef(activeSessionId);
  const numbers = new Intl.NumberFormat(i18n.language);

  const load = useCallback(
    async (forceRefresh = false) => {
      const id = ++requestId.current;
      setLoading(true);
      setError(null);
      try {
        const result = await rpc("usage.summary", {
          ...(workspaceId ? { workspace_id: workspaceId } : {}),
          ...(activeSessionId ? { session_id: activeSessionId } : {}),
          ...periodStarts(new Date()),
          ...(forceRefresh ? { force_refresh: true } : {}),
        });
        if (id === requestId.current) setSummary(result);
      } catch (err) {
        if (id === requestId.current) setError(formatUserErrorMessage(err));
      } finally {
        if (id === requestId.current) setLoading(false);
      }
    },
    [rpc, workspaceId, activeSessionId],
  );

  useEffect(() => {
    if (!workspaceId || prevWorkspaceId.current !== workspaceId || prevSessionId.current !== activeSessionId) {
      setSummary(null);
    }
    prevWorkspaceId.current = workspaceId;
    prevSessionId.current = activeSessionId;
    void load(false);
    return () => {
      requestId.current += 1;
    };
  }, [load, workspaceId, activeSessionId]);

  const scope: UsageScope =
    selectedScope === "session" && !activeSessionId
      ? workspaceId
        ? "workspace"
        : "global"
      : selectedScope === "workspace" && !workspaceId
        ? "global"
        : selectedScope;
  const session = summary?.active_session;
  let metrics: UsageMetricsBucket | undefined;
  if (scope === "session") metrics = session?.metrics;
  else if (scope === "workspace") metrics = summary?.workspace?.[period];
  else metrics = summary?.global[period];
  const periodSummary = scope === "global" ? summary?.global : (summary?.workspace ?? summary?.global);

  const tokens = (value: number) => numbers.format(Math.round(value));
  const gauge = session?.budget_gauge;
  const sessionsById = new Map(sessions.map((item) => [item.session_id, item]));
  const activeRecord = activeSessionId ? sessionsById.get(activeSessionId) : undefined;
  const topSessions = summary?.top_sessions ?? [];
  const maxSessionTokens = Math.max(0, ...topSessions.map((item) => totalTokens(item.metrics)));
  const visibleQuotaWindows = (summary?.quota_windows ?? []).filter((item) => {
    if (item.window_id === "context_window") return false;
    return compactWindowPercent(item) !== null || item.used_value > 0;
  });
  const capturedNow = summary?.captured_at_ms || Date.now();

  return (
    <>
      <div className="nx-ri-toolbar">
        <div className="nx-ri-pills" role="group" aria-label={t("rightPane.usageScope", { defaultValue: "集計範囲" })}>
          {SCOPES.map((item) => (
            <button
              key={item.value}
              type="button"
              className="nx-ri-pill-button"
              aria-pressed={scope === item.value}
              disabled={(item.value === "session" && !activeSessionId) || (item.value === "workspace" && !workspaceId)}
              onClick={() => setScope(item.value)}
            >
              {t(item.key)}
            </button>
          ))}
        </div>
        <button
          type="button"
          className="nx-ri-icon-button"
          aria-label={t("rightPane.refresh", { defaultValue: "再読み込み" })}
          title={t("rightPane.refresh", { defaultValue: "再読み込み" })}
          disabled={loading}
          onClick={() => void load(true)}
        >
          <Icon name="refresh" />
        </button>
      </div>
      {scope !== "session" && (
        <div className="nx-ri-pills" role="group" aria-label={t("rightPane.usagePeriod", { defaultValue: "期間" })}>
          {PERIODS.map((item) => (
            <button
              key={item.value}
              type="button"
              className="nx-ri-pill-button"
              aria-pressed={period === item.value}
              onClick={() => setPeriod(item.value)}
            >
              {t(item.key)}
            </button>
          ))}
        </div>
      )}
      <InspectorError error={error} />
      {metrics ? (
        <section className="nx-usage-card">
          <h3>{t("usageModal.tokenBreakdown")}</h3>
          <TokenBreakdownChart metrics={metrics} />
          <dl className="nx-ri-metrics" data-scope={scope}>
            <div>
              <dt>{t("rightPane.usageInputTokens")}</dt>
              <dd className="mono">{tokens(metrics.input_tokens)}</dd>
            </div>
            <div>
              <dt>{t("rightPane.usageOutputTokens")}</dt>
              <dd className="mono">{tokens(metrics.output_tokens)}</dd>
            </div>
            <div>
              <dt>{t("rightPane.usageCachedTokens")}</dt>
              <dd className="mono">{tokens(metrics.cached_input_tokens)}</dd>
            </div>
            <div>
              <dt>{t("rightPane.usageCacheCreationTokens", { defaultValue: "キャッシュ書込" })}</dt>
              <dd className="mono">{tokens(metrics.cache_creation_input_tokens)}</dd>
            </div>
            <div>
              <dt>{t("rightPane.usageTurns")}</dt>
              <dd className="mono">{tokens(metrics.turn_count)}</dd>
            </div>
            <div>
              <dt>{t("rightPane.usageEstimatedCost")}</dt>
              <dd className="mono" data-metric="cost">
                {formatUsd(metrics.estimated_cost_usd)}
              </dd>
            </div>
            {metrics.unpriced_tokens > 0 && (
              <div className="nx-ri-metric-wide">
                <dt>{t("rightPane.usageUnpricedTokens")}</dt>
                <dd className="mono">{tokens(metrics.unpriced_tokens)}</dd>
              </div>
            )}
          </dl>
        </section>
      ) : (
        !error && <p className="nx-ri-empty">{t("rightPane.usageEmpty", { defaultValue: "使用量データはまだありません。" })}</p>
      )}
      {periodSummary && (
        <section className="nx-usage-card">
          <h3>{t("usageModal.periodComparison")}</h3>
          <PeriodComparisonChart summary={periodSummary} />
        </section>
      )}
      {activeSessionId && (
        <section className="nx-usage-card">
          <h3>
            {t("usageModal.contextGauge")} / {t("usageModal.budgetGauge")}
          </h3>
          <div className="nx-usage-gauges">
            <ContextGauge
              usedTokens={contextUsedTokens}
              model={activeRecord?.model_override ?? session?.model_label}
              driverId={activeRecord?.driver_id ?? session?.driver_id}
            />
            {gauge?.limits_configured && (gauge.turns || gauge.input_tokens || gauge.cost_usd) ? (
              <>
                {gauge.turns && <BudgetRing title={t("rightPane.usageTurns")} item={gauge.turns} format={tokens} />}
                {gauge.input_tokens && (
                  <BudgetRing title={t("rightPane.usageInputTokens")} item={gauge.input_tokens} format={tokens} />
                )}
                {gauge.cost_usd && <BudgetRing title={t("rightPane.usageEstimatedCost")} item={gauge.cost_usd} format={formatUsd} />}
              </>
            ) : (
              <p className="nx-ri-empty">
                {t("rightPane.usageBudgetNone", { defaultValue: "このセッションには予算上限が設定されていません。" })}
              </p>
            )}
          </div>
          {gauge?.limits_configured && <span className="nx-ri-row-sub mono">{gauge.harness_name}</span>}
        </section>
      )}
      {visibleQuotaWindows.length > 0 && (
        <section className="nx-usage-card" data-chart="quota-windows">
          <h3>
            {t("usageModal.tabLimits")} <span className="nx-ri-pill">{visibleQuotaWindows.length}</span>
          </h3>
          <ul className="nx-ri-list">
            {(() => {
              const keyCounts = new Map<string, number>();
              return visibleQuotaWindows.map((item) => {
                const baseKey = `${item.provider_id}:${item.window_id}`;
                const count = (keyCounts.get(baseKey) ?? 0) + 1;
                keyCounts.set(baseKey, count);
                const itemKey = count > 1 ? `${baseKey}#${count}` : baseKey;
                const percent = compactWindowPercent(item);
                const roundedUsed = percent === null ? null : Math.round(percent);
                const roundedRemaining = roundedUsed === null ? null : Math.max(0, Math.min(100, 100 - roundedUsed));
                const remaining = item.resets_at_ms !== undefined ? compactResetTime(item.resets_at_ms - capturedNow, i18n.language) : null;
                return (
                  <li
                    key={itemKey}
                    className="nx-ri-row"
                    data-quota-window={baseKey}
                    data-measure={item.measure_kind}
                  >
                    <span className="nx-ri-row-icon">
                      <ModelIcon driverId={item.provider_id} provider={item.provider_id} size={16} />
                    </span>
                    <div className="nx-ri-row-main">
                      <span className="nx-ri-row-title" title={`${item.provider_display_name} · ${item.window_label}`}>
                        {item.provider_display_name} · {item.window_label}
                      </span>
                      {percent !== null && roundedUsed !== null && (
                        <svg
                          viewBox="0 0 100 6"
                          preserveAspectRatio="none"
                          className="nx-usage-hbar"
                          role="progressbar"
                          aria-label={`${item.provider_display_name} ${item.window_label}`}
                          aria-valuemin={0}
                          aria-valuemax={100}
                          aria-valuenow={roundedUsed}
                        >
                          <rect className="nx-usage-track" x="0" y="0" width="100" height="6" />
                          <rect className="nx-usage-hbar-value" x="0" y="0" width={percent} height="6" />
                        </svg>
                      )}
                      <span className="nx-ri-row-sub mono">
                        {roundedUsed !== null && roundedRemaining !== null
                          ? t("usageModal.quotaPercentSummary", {
                              used: roundedUsed,
                              remaining: roundedRemaining,
                              defaultValue: `${roundedUsed}% 使用中 · 残り ${roundedRemaining}%`,
                            })
                          : item.value_unit === "tokens"
                            ? `${formatCompactTokenCount(item.used_value)} ${t("usageModal.tokensUnit")}`
                            : `${tokens(item.used_value)} ${item.value_unit}`}
                        {remaining && ` · ↻ ${t("usageModal.resetsIn", { time: remaining })}`}
                      </span>
                    </div>
                  </li>
                );
              });
            })()}
          </ul>
        </section>
      )}
      <section className="nx-usage-card">
        <h3>
          {t("usageModal.sessionRanking")} <span className="nx-ri-pill">{topSessions.length}</span>
        </h3>
        {topSessions.length === 0 ? (
          <p className="nx-ri-empty">{t("rightPane.usageEmpty", { defaultValue: "使用量データはまだありません。" })}</p>
        ) : (
          <ul className="nx-ri-list" data-chart="sessions">
            {topSessions.map((item) => {
              const record = sessionsById.get(item.session_id);
              const model = record?.model_override ?? item.model_label;
              const total = totalTokens(item.metrics);
              const label = formatSessionModelEffort(model, record?.reasoning_effort, item.driver_id);
              const body = (
                <>
                  <span className="nx-ri-row-title">{item.title}</span>
                  {label && <span className="nx-ri-row-model">{label}</span>}
                  <svg viewBox="0 0 100 6" preserveAspectRatio="none" className="nx-usage-hbar" aria-hidden="true">
                    <rect className="nx-usage-track" x="0" y="0" width="100" height="6" />
                    <rect className="nx-usage-hbar-value" x="0" y="0" width={safeRatio(total, maxSessionTokens) * 100} height="6" />
                  </svg>
                  <span className="nx-ri-row-sub mono">
                    {tokens(total)} tok ·{" "}
                    {item.auth_layer === "plan_cli"
                      ? t("rightPane.usagePlanCli", { defaultValue: "定額プラン" })
                      : formatUsd(item.metrics.estimated_cost_usd)}
                  </span>
                </>
              );
              return (
                <li key={item.session_id} className="nx-ri-row" data-usage-session={item.session_id}>
                  <span className="nx-ri-row-icon">
                    <ModelIcon model={model} driverId={item.driver_id} size={16} />
                  </span>
                  {onOpenSession ? (
                    <button
                      type="button"
                      className="nx-ri-row-main"
                      title={t("usageModal.openSession")}
                      onClick={() => onOpenSession(item.session_id, item.workspace_id)}
                    >
                      {body}
                    </button>
                  ) : (
                    <div className="nx-ri-row-main">{body}</div>
                  )}
                </li>
              );
            })}
          </ul>
        )}
      </section>
      {(summary?.quota_notes.length ?? 0) > 0 && (
        <InspectorSection section="quotaNotes" title={t("rightPane.usageQuotaNotes")} count={summary!.quota_notes.length}>
          <ul className="nx-ri-list">
            {summary!.quota_notes.map((note) => (
              <li key={note.driver_or_provider_id} className="nx-ri-note" data-quota-kind={note.quota_note_kind}>
                <span className="nx-ri-row-title">
                  <ModelIcon driverId={note.driver_or_provider_id} provider={note.driver_or_provider_id} size={14} />{" "}
                  {note.display_name}
                </span>
                <span className="nx-ri-row-sub">
                  {t(`rightPane.quotaNote.${note.quota_note_kind}`, {
                    defaultValue: QUOTA_NOTE_DEFAULTS[note.quota_note_kind],
                  })}
                  {!note.pricing_available &&
                    note.quota_note_kind !== "local_free" &&
                    ` ${t("rightPane.quotaNoPricing", { defaultValue: "単価未設定のため USD 換算していません。" })}`}
                </span>
              </li>
            ))}
          </ul>
        </InspectorSection>
      )}
    </>
  );
}
