import type {
  BudgetGaugeItem,
  QuotaNoteKind,
  UsageMetricsBucket,
  UsagePeriodSummary,
  UsageSummaryResult,
  WorkspaceRecord,
} from "@nexum/rpc-types";
import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon, ModelIcon } from "../components/icons";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import { InspectorError, InspectorSection } from "./InspectorSection";

type UsagePeriod = keyof UsagePeriodSummary;
type UsageScope = "session" | "workspace" | "global";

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

const QUOTA_NOTE_DEFAULTS: Record<QuotaNoteKind, string> = {
  harness_budgeted: "内蔵ハーネスの Policy & Budget で上限を管理しています。",
  api_pay_as_you_go: "API 従量課金です。金額は単価表に基づく推定値です。",
  plan_cli_managed: "公式 CLI の定額プランです。残り利用枠は公開されていないため表示できません。",
  local_free: "ローカルモデルのため課金は発生しません。",
};

/** ローカル時刻の今日 0 時と今月 1 日 0 時（epoch ミリ秒）。 */
export function periodStarts(now: Date): { today_start_ms: number; month_start_ms: number } {
  return {
    today_start_ms: new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime(),
    month_start_ms: new Date(now.getFullYear(), now.getMonth(), 1).getTime(),
  };
}

/** 予算ゲージの段階。80% 以上で `warn`、100% 以上で `over`。 */
export function gaugeLevel(ratio: number): "ok" | "warn" | "over" {
  return ratio >= 1 ? "over" : ratio >= 0.8 ? "warn" : "ok";
}

function formatUsd(value: number): string {
  return `$${value.toFixed(value > 0 && value < 0.01 ? 4 : 2)}`;
}

function BudgetGauge({
  title,
  item,
  format,
}: {
  title: string;
  item: BudgetGaugeItem;
  format: (value: number) => string;
}) {
  const { t } = useTranslation();
  const level = gaugeLevel(item.ratio);
  const percent = Math.round(item.ratio * 100);
  return (
    <div className="nx-ri-gauge" data-level={level} data-gauge={title}>
      <div className="nx-ri-card-head">
        <span>{title}</span>
        <span className="mono">
          {format(item.used)} / {format(item.limit)}
        </span>
      </div>
      <div
        className="nx-ri-progress"
        role="progressbar"
        aria-label={title}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={percent}
      >
        <span style={{ width: `${Math.min(100, Math.max(0, percent))}%` }} />
      </div>
      <span className="nx-ri-row-sub">{t("rightPane.usageBudgetRemaining", { remaining: format(Math.max(0, item.remaining)) })}</span>
    </div>
  );
}

/** 第 3 タブ: `usage.summary` の期間別トークン・推定コスト、ハーネス予算残枠、セッション別内訳、課金形態の注記。 */
export function UsageQuotaTab({
  workspace,
  activeSessionId,
  rpc,
}: {
  workspace: WorkspaceRecord | null;
  activeSessionId?: string | null;
  rpc: RpcCaller;
}) {
  const { t, i18n } = useTranslation();
  const [period, setPeriod] = useState<UsagePeriod>("today");
  const [selectedScope, setScope] = useState<UsageScope>("session");
  const [summary, setSummary] = useState<UsageSummaryResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const requestId = useRef(0);
  const workspaceId = workspace?.workspace_id;
  const numbers = new Intl.NumberFormat(i18n.language);

  const load = useCallback(async () => {
    const id = ++requestId.current;
    setLoading(true);
    setError(null);
    try {
      const result = await rpc("usage.summary", {
        ...(workspaceId ? { workspace_id: workspaceId } : {}),
        ...(activeSessionId ? { session_id: activeSessionId } : {}),
        ...periodStarts(new Date()),
      });
      if (id === requestId.current) setSummary(result);
    } catch (err) {
      if (id === requestId.current) setError(err instanceof Error ? err.message : String(err));
    } finally {
      if (id === requestId.current) setLoading(false);
    }
  }, [rpc, workspaceId, activeSessionId]);

  useEffect(() => {
    setSummary(null);
    void load();
    return () => {
      requestId.current += 1;
    };
  }, [load]);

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

  const tokens = (value: number) => numbers.format(Math.round(value));
  const gauge = session?.budget_gauge;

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
          onClick={() => void load()}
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
      ) : (
        !error && <p className="nx-ri-empty">{t("rightPane.usageEmpty", { defaultValue: "使用量データはまだありません。" })}</p>
      )}
      {session && (
        <InspectorSection section="budget" title={t("rightPane.usageBudgetTitle")}>
          {gauge?.limits_configured && (gauge.turns || gauge.input_tokens || gauge.cost_usd) ? (
            <div className="nx-ri-gauges">
              <span className="nx-ri-row-sub mono">{gauge.harness_name}</span>
              {gauge.turns && <BudgetGauge title={t("rightPane.usageTurns")} item={gauge.turns} format={tokens} />}
              {gauge.input_tokens && (
                <BudgetGauge title={t("rightPane.usageInputTokens")} item={gauge.input_tokens} format={tokens} />
              )}
              {gauge.cost_usd && (
                <BudgetGauge title={t("rightPane.usageEstimatedCost")} item={gauge.cost_usd} format={formatUsd} />
              )}
            </div>
          ) : (
            <p className="nx-ri-empty">
              {t("rightPane.usageBudgetNone", { defaultValue: "このセッションには予算上限が設定されていません。" })}
            </p>
          )}
        </InspectorSection>
      )}
      <InspectorSection
        section="sessions"
        title={t("rightPane.usageSessions", { defaultValue: "セッション別内訳" })}
        count={summary?.top_sessions.length ?? 0}
      >
        {(summary?.top_sessions.length ?? 0) === 0 ? (
          <p className="nx-ri-empty">{t("rightPane.usageEmpty", { defaultValue: "使用量データはまだありません。" })}</p>
        ) : (
          <ul className="nx-ri-list">
            {summary!.top_sessions.map((item) => (
              <li key={item.session_id} className="nx-ri-row" data-usage-session={item.session_id}>
                <span className="nx-ri-row-icon">
                  <ModelIcon model={item.model_label} driverId={item.driver_id} size={16} />
                </span>
                <div className="nx-ri-row-main">
                  <span className="nx-ri-row-title">{item.title}</span>
                  <span className="nx-ri-row-sub mono">
                    {tokens(item.metrics.input_tokens + item.metrics.output_tokens)} tok ·{" "}
                    {item.auth_layer === "plan_cli"
                      ? t("rightPane.usagePlanCli", { defaultValue: "定額プラン" })
                      : formatUsd(item.metrics.estimated_cost_usd)}
                  </span>
                </div>
              </li>
            ))}
          </ul>
        )}
      </InspectorSection>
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
