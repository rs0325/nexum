import { useId, useState } from "react";
import { resolveModelBrand } from "../components/ModelIcon";
import { safeRatio } from "../right-pane/UsageQuotaTab";

/** 日別折れ線グラフの 1 系列。`values` は `dates` と同じ長さ・順序で並べる。 */
export interface ChartSeries {
  id: string;
  label: string;
  values: number[];
}

/** 種類別帯バーの 1 区分。`key` は CSS の配色（`data-segment`）に使う。 */
export interface TypeSegment {
  key: "new_input" | "cached_read" | "cache_write" | "output";
  label: string;
  value: number;
}

export type UsageLevel = "ok" | "warn" | "danger";

const CHART_WIDTH = 560;
const CHART_HEIGHT = 220;
const PLOT_LEFT = 60;
const PLOT_RIGHT = 8;
const PLOT_TOP = 8;
const PLOT_BOTTOM = 196;
const DONUT_RADIUS = 40;
const DONUT_CIRCUMFERENCE = 2 * Math.PI * DONUT_RADIUS;

/** 0 から `max` 以上までを 1・2・2.5・5 系の刻みで約 `count` 分割した目盛り。`max` が 0 以下・非有限なら `[0]`。 */
export function niceTicks(max: number, count = 4): number[] {
  if (!Number.isFinite(max) || max <= 0) return [0];
  const raw = max / count;
  if (!Number.isFinite(raw) || raw <= 0) return [0, max];
  const magnitude = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 2.5, 5, 10].map((factor) => factor * magnitude).find((value) => value >= raw);
  if (!step || !Number.isFinite(step) || step <= 0) return [0, max];
  const length = Math.min(12, Math.max(2, Math.ceil(max / step - 1e-9) + 1));
  const ticks: number[] = [];
  for (let index = 0; index < length; index += 1) {
    const value = index * step;
    if (!Number.isFinite(value)) {
      if (ticks[ticks.length - 1] !== max) ticks.push(max);
      break;
    }
    ticks.push(value);
  }
  return ticks.length > 0 ? ticks : [0, max];
}

/** 上限枠の使用率 % の段階。75% 以上で `warn`（琥珀）、90% 以上で `danger`（赤）。 */
export function usageLevel(usedPercent: number): UsageLevel {
  return usedPercent >= 90 ? "danger" : usedPercent >= 75 ? "warn" : "ok";
}

/** プロバイダー・モデルの系列色を決めるブランド識別子（CSS の `data-brand`）。 */
export function seriesBrand(id: string): string {
  return resolveModelBrand({ provider: id, driverId: id });
}

/**
 * 日別マルチ系列の折れ線＋薄グラデーションのエリアグラフ。
 * 全系列 0・1 日分だけ・空配列でも座標に `NaN` を出さない。各日の列にホバーするとその日の内訳を示す。
 */
export function DailyLineChart({
  title,
  dates,
  series,
  formatValue,
  formatDate,
}: {
  title: string;
  dates: string[];
  series: ChartSeries[];
  formatValue: (value: number) => string;
  formatDate: (dateKey: string) => string;
}) {
  const chartId = useId();
  const [hover, setHover] = useState<number | null>(null);
  const activeHover = hover !== null && hover >= 0 && hover < dates.length ? hover : null;
  const max = Math.max(0, ...series.flatMap((item) => item.values.filter(Number.isFinite)));
  const ticks = niceTicks(max);
  const scaleMax = ticks[ticks.length - 1] || 1;
  const plotWidth = CHART_WIDTH - PLOT_LEFT - PLOT_RIGHT;
  const step = dates.length > 1 ? plotWidth / (dates.length - 1) : 0;
  const x = (index: number) => (dates.length > 1 ? PLOT_LEFT + index * step : PLOT_LEFT + plotWidth / 2);
  const y = (value: number) => PLOT_BOTTOM - (PLOT_BOTTOM - PLOT_TOP) * safeRatio(value, scaleMax);
  const labelIndexes =
    dates.length === 0
      ? []
      : [...new Set([0, Math.floor((dates.length - 1) / 2), dates.length - 1])].filter(
          (index) => index >= 0 && index < dates.length,
        );
  const columnWidth = dates.length > 1 ? step : plotWidth;

  return (
    <figure className="nx-usage-line" data-chart="daily">
      <figcaption className="nx-usage-section-title">{title}</figcaption>
      <div className="nx-usage-line-frame">
        <svg viewBox={`0 0 ${CHART_WIDTH} ${CHART_HEIGHT}`} role="img" aria-label={title} onMouseLeave={() => setHover(null)}>
          {ticks.map((tick) => (
            <g key={tick}>
              <line className="nx-usage-grid" x1={PLOT_LEFT} x2={CHART_WIDTH - PLOT_RIGHT} y1={y(tick)} y2={y(tick)} />
              <text className="nx-usage-axis" x={PLOT_LEFT - 8} y={y(tick) + 4} textAnchor="end">
                {tick === 0 ? "0" : formatValue(tick)}
              </text>
            </g>
          ))}
          {series.map((item, seriesIndex) => {
            const points = item.values.map((value, index) => `${x(index)},${y(value)}`);
            const gradientId = `${chartId}-fill-${seriesIndex}`;
            return (
              <g key={item.id} className="nx-usage-series" data-series={item.id} data-brand={seriesBrand(item.id)}>
                <defs>
                  <linearGradient id={gradientId} x1="0" x2="0" y1="0" y2="1">
                    <stop offset="0%" className="nx-usage-fill-stop" stopOpacity="0.28" />
                    <stop offset="100%" className="nx-usage-fill-stop" stopOpacity="0" />
                  </linearGradient>
                </defs>
                {points.length > 0 && (
                  <path
                    className="nx-usage-area"
                    fill={`url(#${gradientId})`}
                    d={`M${x(0)},${PLOT_BOTTOM} L${points.join(" L")} L${x(points.length - 1)},${PLOT_BOTTOM} Z`}
                  />
                )}
                {points.length > 0 && <path className="nx-usage-stroke" d={`M${points.join(" L")}`} />}
                {points.length === 1 && <circle className="nx-usage-point" cx={x(0)} cy={y(item.values[0])} r="3" />}
              </g>
            );
          })}
          {labelIndexes.map((index) => (
            <text key={index} className="nx-usage-axis" x={x(index)} y={CHART_HEIGHT - 6} textAnchor={index === 0 && dates.length > 1 ? "start" : index === dates.length - 1 && dates.length > 1 ? "end" : "middle"}>
              {formatDate(dates[index])}
            </text>
          ))}
          {activeHover !== null && (
            <line className="nx-usage-crosshair" x1={x(activeHover)} x2={x(activeHover)} y1={PLOT_TOP} y2={PLOT_BOTTOM} />
          )}
          {dates.map((date, index) => (
            <rect
              key={date}
              className="nx-usage-hit"
              data-date={date}
              x={x(index) - columnWidth / 2}
              y={PLOT_TOP}
              width={columnWidth}
              height={PLOT_BOTTOM - PLOT_TOP}
              onMouseEnter={() => setHover(index)}
            />
          ))}
        </svg>
        {activeHover !== null && (
          <div
            className="nx-usage-tooltip"
            role="tooltip"
            style={{ left: `${(x(activeHover) / CHART_WIDTH) * 100}%` }}
            data-flip={x(activeHover) > CHART_WIDTH / 2 ? "true" : undefined}
          >
            <strong>{formatDate(dates[activeHover])}</strong>
            {series.map((item) => (
              <span key={item.id} data-brand={seriesBrand(item.id)}>
                <i className="nx-usage-dot" />
                {item.label}
                <b className="mono">{formatValue(item.values[activeHover] ?? 0)}</b>
              </span>
            ))}
          </div>
        )}
      </div>
    </figure>
  );
}

/** 種類別（入力・キャッシュ読取・キャッシュ書込・出力）の角丸スタック横帯バーと凡例。 */
export function TypeStackBar({
  title,
  segments,
  formatValue,
}: {
  title: string;
  segments: TypeSegment[];
  formatValue: (value: number) => string;
}) {
  const total = segments.reduce((sum, item) => sum + item.value, 0);
  return (
    <section className="nx-usage-types" data-chart="types">
      <h3 className="nx-usage-section-title">{title}</h3>
      <div className="nx-usage-stack" role="img" aria-label={title}>
        {segments.map(
          (item) =>
            item.value > 0 && (
              <span
                key={item.key}
                data-segment={item.key}
                style={{ flexGrow: safeRatio(item.value, total) }}
                title={`${item.label}: ${formatValue(item.value)}`}
              />
            ),
        )}
      </div>
      <ul className="nx-usage-legend">
        {segments.map((item) => (
          <li key={item.key}>
            <span className="nx-usage-swatch" data-segment={item.key} />
            <span>{item.label}</span>
            <span className="mono">{formatValue(item.value)}</span>
          </li>
        ))}
      </ul>
    </section>
  );
}

/**
 * 上限枠の純 SVG ドーナツ円グラフ。`ratio`（0..1、使用割合）を渡すと使用分の円弧を描き、
 * `null` なら使用率を算出できない枠としてニュートラルな全周リングだけを描く。
 */
export function QuotaDonut({
  label,
  ratio,
  level = "ok",
  center,
  sub,
}: {
  label: string;
  ratio: number | null;
  level?: UsageLevel;
  center: string;
  sub: string;
}) {
  const filled = DONUT_CIRCUMFERENCE * safeRatio(ratio ?? 0, 1);
  return (
    <svg
      viewBox="0 0 100 100"
      className="nx-usage-donut"
      data-level={ratio === null ? "observed" : level}
      role={ratio === null ? "img" : "meter"}
      aria-label={label}
      {...(ratio === null ? {} : { "aria-valuemin": 0, "aria-valuemax": 100, "aria-valuenow": Math.round(safeRatio(ratio, 1) * 100) })}
    >
      <circle className="nx-usage-donut-track" cx="50" cy="50" r={DONUT_RADIUS} />
      {ratio !== null && filled > 0 && (
        <circle
          className="nx-usage-donut-value"
          cx="50"
          cy="50"
          r={DONUT_RADIUS}
          strokeDasharray={`${filled} ${DONUT_CIRCUMFERENCE}`}
          transform="rotate(-90 50 50)"
        />
      )}
      <text className="nx-usage-donut-center" x="50" y="50" textAnchor="middle">
        {center}
      </text>
      <text className="nx-usage-donut-sub" x="50" y="66" textAnchor="middle">
        {sub}
      </text>
    </svg>
  );
}
