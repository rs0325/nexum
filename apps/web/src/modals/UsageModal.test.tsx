import type { SessionSummary, UsageMetricsBucket, UsageSummaryResult, WorkspaceRecord } from "@nexum/rpc-types";
import usageModalSource from "./UsageModal.tsx?raw";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DaemonRpcError } from "../daemon-client/http";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import "../i18n";
import { cacheHitRate, safeRatio, totalTokens } from "../right-pane/UsageQuotaTab";
import { niceTicks, usageLevel } from "./UsageCharts";
import UsageModalDefault, {
  clearUsageSummaryCache,
  formatCompact,
  formatMicroUsd,
  formatRemaining,
  quotaUsedPercent,
  UsageModal,
  type UsageModalProps,
} from "./UsageModal";

const NOW = 1_800_000_000_000;

const workspace: WorkspaceRecord = {
  workspace_id: "ws1",
  name: "repo",
  root_path: "/repo",
  is_git_repo: true,
  sort_order: 0,
  is_collapsed: false,
  created_at_ms: 0,
  updated_at_ms: 0,
};

function bucket(overrides: Partial<UsageMetricsBucket> = {}): UsageMetricsBucket {
  return {
    turn_count: 0,
    input_tokens: 0,
    output_tokens: 0,
    cached_input_tokens: 0,
    cache_creation_input_tokens: 0,
    estimated_cost_usd: 0,
    unpriced_tokens: 0,
    ...overrides,
  };
}

function usage(overrides: Partial<UsageSummaryResult> = {}): UsageSummaryResult {
  return {
    captured_at_ms: NOW,
    global: { today: bucket(), this_month: bucket(), all_time: bucket() },
    active_session: {
      session_id: "s1",
      workspace_id: "ws1",
      title: "アクティブ",
      driver_id: "claude-code",
      auth_layer: "plan_cli",
      model_label: "claude-opus-4-6",
      metrics: bucket(),
      compaction_count: 0,
    },
    top_sessions: [],
    quota_notes: [],
    selected_period: "30d",
    window_totals: {
      session_count: 0,
      turn_count: 0,
      processed_tokens: 0,
      cached_input_tokens: 0,
      uncached_input_tokens: 0,
      cache_creation_input_tokens: 0,
      output_tokens: 0,
      unpriced_tokens: 0,
      total_cost_microdollars: 0,
      input_cost_microdollars: 0,
      cache_read_cost_microdollars: 0,
      cache_write_cost_microdollars: 0,
      output_cost_microdollars: 0,
      cache_savings_microdollars: 0,
    },
    cache_savings_microdollars: 0,
    by_provider: [],
    by_model: [],
    daily_series: [],
    quota_windows: [],
    ...overrides,
  };
}

function provider(id: string, name: string, sessions: number, cost: number, tokens: number, costShare: number, tokenShare: number) {
  return {
    provider_id: id,
    display_name: name,
    session_count: sessions,
    processed_tokens: tokens,
    cost_microdollars: cost,
    pricing_known: true,
    cost_share_ratio: costShare,
    token_share_ratio: tokenShare,
  };
}

function model(id: string, providerId: string, cost: number, tokens: number, costShare: number, tokenShare: number, priced = true) {
  return {
    provider_id: providerId,
    provider_display_name: providerId,
    model_id: id,
    model_display_name: id,
    session_count: 1,
    processed_tokens: tokens,
    cost_microdollars: cost,
    pricing_known: priced,
    cost_share_ratio: costShare,
    token_share_ratio: tokenShare,
  };
}

function day(key: string, cost: number, tokens: number, cells: [string, number][]) {
  return {
    date_key: key,
    bucket_start_ms: 0,
    total_cost_microdollars: cost,
    total_processed_tokens: tokens,
    providers: cells.map(([id, value]) => ({ provider_id: id, cost_microdollars: value, processed_tokens: value * 2 })),
  };
}

function dashboard(): UsageSummaryResult {
  return usage({
    window_totals: {
      session_count: 808,
      turn_count: 9_000,
      processed_tokens: 13_100_000_000,
      cached_input_tokens: 12_800_000_000,
      uncached_input_tokens: 251_000_000,
      cache_creation_input_tokens: 10_000_000,
      output_tokens: 39_500_000,
      unpriced_tokens: 0,
      total_cost_microdollars: 2_608_340_000,
      input_cost_microdollars: 449_060_000,
      cache_read_cost_microdollars: 1_684_570_000,
      cache_write_cost_microdollars: 21_140_000,
      output_cost_microdollars: 453_570_000,
      cache_savings_microdollars: 31_725_330_000,
    },
    cache_savings_microdollars: 31_725_330_000,
    by_provider: [
      provider("claude-code", "Claude Code", 5, 52_500_000, 141_000_000, 0.02, 0.011),
      provider("codex", "Codex", 796, 2_547_270_000, 12_900_000_000, 0.977, 0.95),
      provider("antigravity", "Antigravity", 7, 8_570_000, 500_000_000, 0.003, 0.039),
    ],
    by_model: [
      model("codex-auto-review", "codex", 0, 13_300_000_000, 0, 0.6, false),
      model("claude-opus-5-5", "claude-code", 24_100_000, 60_200_000, 0.009, 0.05),
      model("gpt-6.1-sol", "codex", 2_506_290_000, 12_100_000_000, 0.961, 0.35),
    ],
    daily_series: [
      day("2026-12-13", 769_930_000, 2_010_000_000, [
        ["codex", 670_000],
        ["claude-code", 297_780_000],
        ["antigravity", 471_480_000],
      ]),
      day("2026-12-14", 330_790_000, 858_000_000, [
        ["codex", 910_000],
        ["claude-code", 145_860_000],
        ["antigravity", 184_020_000],
      ]),
      day("2026-12-15", 226_030_000, 768_000_000, [
        ["codex", 720_000],
        ["antigravity", 225_310_000],
      ]),
    ],
    quota_windows: [
      {
        provider_id: "codex",
        provider_display_name: "Codex",
        window_id: "session",
        window_label: "Session",
        measure_kind: "exact_limit",
        remaining_percent: 94,
        used_percent: 6,
        source_kind: "official_telemetry",
        used_value: 6,
        limit_value: 100,
        value_unit: "percent",
        resets_at_ms: NOW + 71 * 60_000,
      },
      {
        provider_id: "codex",
        provider_display_name: "Codex",
        window_id: "weekly",
        window_label: "Weekly",
        measure_kind: "exact_limit",
        remaining_percent: 64,
        used_value: 30,
        limit_value: 100,
        value_unit: "percent",
      },
      {
        provider_id: "claude",
        provider_display_name: "Claude",
        window_id: "5h",
        window_label: "Session (5h)",
        measure_kind: "observed_window_only",
        used_value: 2_500_000,
        value_unit: "tokens",
        resets_at_ms: NOW + (3 * 24 + 21) * 3_600_000,
      },
      {
        provider_id: "claude",
        provider_display_name: "Claude",
        window_id: "context_window",
        window_label: "Context",
        measure_kind: "exact_limit",
        remaining_percent: 40,
        used_value: 120_000,
        limit_value: 200_000,
        value_unit: "tokens",
      },
      {
        provider_id: "nexum-harness",
        provider_display_name: "Nexum Harness",
        window_id: "harness_cost",
        window_label: "Harness Budget",
        measure_kind: "exact_limit",
        used_value: 970_000,
        limit_value: 1_000_000,
        value_unit: "microdollars",
      },
    ],
  });
}

const sessions = [
  {
    session_id: "s1",
    workspace_id: "ws1",
    driver_id: "claude-code",
    title: "アクティブ",
    status: "idle",
    target: { kind: "local" },
    model_override: "claude-opus-4-6",
    reasoning_effort: "high",
    sort_order: 0,
    project_sort_order: 0,
    created_at_ms: 0,
    updated_at_ms: 0,
  },
] as SessionSummary[];

function renderModal(overrides: Partial<UsageModalProps> = {}, result: UsageSummaryResult = dashboard()) {
  const rpc = vi.fn(async () => result);
  const onClose = vi.fn();
  const view = render(
    <UsageModal
      workspace={workspace}
      activeSessionId="s1"
      sessions={sessions}
      rpc={rpc as unknown as RpcCaller}
      onClose={onClose}
      {...overrides}
    />,
  );
  return { ...view, rpc, onClose };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

const root = () => document.querySelector('[data-usage-modal-root="true"]') as HTMLElement;
const cellTexts = (row: HTMLTableRowElement) => Array.from(row.cells).map((cell, index) => (index === 1 ? cell.querySelector(".nx-usage-model")!.lastChild!.textContent : cell.textContent));
const pressed = (name: string) => screen.getByRole("button", { name }).getAttribute("aria-pressed");

afterEach(() => {
  cleanup();
  clearUsageSummaryCache();
  vi.restoreAllMocks();
  localStorage.clear();
});

describe("UsageModal", () => {
  it("遅延チャンク署名・default export を持ち、ヘッダ左はタイトルのみで環境・プロバイダーのフィルタを置かない", async () => {
    expect(UsageModalDefault).toBe(UsageModal);
    const { rpc, onClose } = renderModal();
    const dialog = screen.getByRole("dialog", { name: "使用量" });
    expect(root()).not.toBeNull();
    expect(within(dialog).getByRole("heading", { level: 2 }).textContent).toBe("使用量");
    expect(within(dialog).queryByRole("combobox")).toBeNull();
    expect(dialog.textContent).not.toMatch(/すべての環境|すべてのプロバイダー/);
    expect(["過去 24 時間", "7 日間", "30 日間", "90 日間", "コスト", "トークン", "上限"].map(pressed)).toEqual([
      "false",
      "false",
      "true",
      "false",
      "true",
      "false",
      "false",
    ]);
    await waitFor(() =>
      expect(rpc).toHaveBeenCalledWith("usage.summary", {
        period: "30d",
        tz_offset_minutes: new Date().getTimezoneOffset(),
        workspace_id: "ws1",
        session_id: "s1",
      }),
    );

    fireEvent.click(within(dialog).getByRole("button", { name: "閉じる" }));
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.click(dialog);
    expect(onClose).toHaveBeenCalledTimes(2);
  });

  it("期間切替・更新ボタンで再取得し、古い応答は反映しない", async () => {
    const first = deferred<UsageSummaryResult>();
    const second = deferred<UsageSummaryResult>();
    const rpc = vi.fn().mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    render(<UsageModal workspace={null} rpc={rpc as unknown as RpcCaller} onClose={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: "7 日間" }));
    expect(rpc).toHaveBeenLastCalledWith("usage.summary", { period: "7d", tz_offset_minutes: new Date().getTimezoneOffset() });
    expect(pressed("7 日間")).toBe("true");

    await act(async () => second.resolve(dashboard()));
    await act(async () => first.resolve(usage()));
    expect(screen.getByText("$2,608.34")).toBeTruthy();

    rpc.mockResolvedValue(dashboard());
    fireEvent.click(screen.getByRole("button", { name: "再読み込み" }));
    await waitFor(() => expect(rpc).toHaveBeenCalledTimes(3));
  });

  it("コストモード: ヒーロー額・プロバイダー別行・日別折れ線・合計 KPI・種類別帯バー・モデル内訳を描く", async () => {
    renderModal();
    expect(await screen.findByText("$2,608.34")).toBeTruthy();
    expect(root().querySelector(".nx-usage-hero-sub")!.textContent).toMatch(/^808 セッション · API の推定額/);
    expect(screen.getByTitle(/従量 API 参考単価に基づく推定額/).textContent).toContain("API の推定額");

    const providers = Array.from(root().querySelectorAll("[data-usage-provider]"));
    expect(providers.map((item) => item.getAttribute("data-usage-provider"))).toEqual(["codex", "claude-code", "antigravity"]);
    expect(within(providers[0] as HTMLElement).getByText("$2,547.27")).toBeTruthy();
    expect(within(providers[0] as HTMLElement).getByText("コストの 97.7% · 12.9B トークン")).toBeTruthy();
    expect(providers[0].querySelector('[data-model-brand="openai"]')).not.toBeNull();

    const chart = screen.getByRole("img", { name: "1 日ごとのコスト" });
    expect(chart.querySelectorAll(".nx-usage-stroke")).toHaveLength(3);
    expect(Array.from(chart.querySelectorAll(".nx-usage-axis")).map((item) => item.textContent)).toEqual([
      "0",
      "$200.00",
      "$400.00",
      "$600.00",
      "12月13日",
      "12月14日",
      "12月15日",
    ]);
    fireEvent.mouseEnter(chart.querySelector('[data-date="2026-12-14"]')!);
    const tooltip = screen.getByRole("tooltip");
    expect(tooltip.textContent).toContain("12月14日");
    expect(tooltip.textContent).toContain("$145.86");
    fireEvent.mouseLeave(chart);
    expect(screen.queryByRole("tooltip")).toBeNull();

    const kpis = Array.from(root().querySelectorAll(".nx-usage-kpis > div")).map((item) => item.textContent);
    expect(kpis).toEqual([
      "処理トークン13.1B",
      "キャッシュされた入力12.8B",
      "キャッシュされていない入力251M",
      "出力39.5M",
      "キャッシュによる節約$31,725.33",
    ]);

    const bar = screen.getByRole("img", { name: "種類別のコスト" });
    const grow = (key: string) => Number((bar.querySelector(`[data-segment="${key}"]`) as HTMLElement).style.flexGrow);
    expect(grow("cached_read")).toBeCloseTo(1_684.57 / 2_608.34, 5);
    expect(screen.getByText("$1,684.57")).toBeTruthy();

    const rows = Array.from(root().querySelectorAll("[data-usage-model]")) as HTMLTableRowElement[];
    expect(rows.map((row) => row.getAttribute("data-usage-model"))).toEqual(["gpt-6.1-sol", "claude-opus-5-5", "codex-auto-review"]);
    expect(cellTexts(rows[0])).toEqual(["1", "gpt-6.1-sol", "$2,506.29", "96.1%", "12.1B"]);
    expect(within(rows[2]).getByText("価格不明")).toBeTruthy();
    const barWidth = (row: HTMLTableRowElement) => (row.querySelector(".nx-usage-model-bar") as HTMLElement).style.width;
    expect(barWidth(rows[0])).toBe("100%");
    expect(parseFloat(barWidth(rows[1]))).toBeCloseTo((0.009 / 0.961) * 100, 5);
    expect(document.body.innerHTML).not.toContain("NaN");
  });

  it("内訳を「日」に切り替えると日付降順・プロバイダー別列・太字合計の表になる", async () => {
    renderModal();
    await screen.findByText("$2,608.34");
    fireEvent.click(screen.getByRole("button", { name: "日" }));
    expect(pressed("日")).toBe("true");
    const table = root().querySelector(".nx-usage-breakdown table") as HTMLTableElement;
    expect(Array.from(table.tHead!.rows[0].cells).map((cell) => cell.textContent)).toEqual([
      "日",
      "Codex",
      "Claude Code",
      "Antigravity",
      "合計",
      "トークン",
    ]);
    const rows = Array.from(table.tBodies[0].rows);
    expect(rows.map((row) => row.getAttribute("data-usage-day"))).toEqual(["2026-12-15", "2026-12-14", "2026-12-13"]);
    expect(Array.from(rows[0].cells).map((cell) => cell.textContent)).toEqual(["12月15日", "$0.72", "—", "$225.31", "$226.03", "768M"]);
    expect(rows[0].cells[4].className).toContain("nx-usage-strong");
  });

  it("トークンモード: 総処理トークン・日別処理トークン・種類別トークン・トークン降順の内訳へ切り替える", async () => {
    renderModal();
    await screen.findByText("$2,608.34");
    fireEvent.click(screen.getByRole("button", { name: "トークン" }));
    expect(root().querySelector(".nx-usage-hero-value")!.textContent).toBe("13.1B");
    expect(screen.getByRole("img", { name: "1 日ごとの処理トークン" })).toBeTruthy();
    expect(screen.getByRole("img", { name: "種類別のトークン" })).toBeTruthy();
    expect(screen.queryByText("API の推定額")).toBeNull();

    const providers = Array.from(root().querySelectorAll("[data-usage-provider]")) as HTMLElement[];
    expect(providers.map((item) => item.getAttribute("data-usage-provider"))).toEqual(["codex", "antigravity", "claude-code"]);
    expect(within(providers[0]).getByText("トークンの 95.0% · $2,547.27")).toBeTruthy();

    const rows = Array.from(root().querySelectorAll("[data-usage-model]")) as HTMLTableRowElement[];
    expect(rows.map((row) => row.getAttribute("data-usage-model"))).toEqual(["codex-auto-review", "gpt-6.1-sol", "claude-opus-5-5"]);
    expect(cellTexts(rows[0])).toEqual(["1", "codex-auto-review", "価格不明", "60.0%", "13.3B"]);
  });

  it("上限モード: 公式テレメトリ枠は正確な %、観測枠は偽の % なしで実消費トークンを表示し、上限編集 UI を持たない", async () => {
    renderModal();
    await screen.findByText("$2,608.34");
    fireEvent.click(screen.getByRole("button", { name: "上限" }));
    expect(screen.queryByRole("button", { name: "7 日間" })).toBeNull();
    expect(screen.queryByRole("button", { name: "上限を編集" })).toBeNull();
    expect(screen.queryByText("上限を編集")).toBeNull();
    expect(screen.queryByText("利用枠の上限設定")).toBeNull();
    expect(Array.from(root().querySelectorAll("[data-usage-provider]")).map((item) => item.getAttribute("data-usage-provider"))).toEqual([
      "codex",
      "claude",
      "nexum-harness",
    ]);

    const session = screen.getByRole("meter", { name: "Session" });
    expect(session.getAttribute("aria-valuenow")).toBe("6");
    expect(session.getAttribute("data-level")).toBe("ok");
    expect(within(session).getByText("6%")).toBeTruthy();
    expect(within(session).getByText("使用")).toBeTruthy();
    const sessionCard = root().querySelector('[data-usage-window="session"]') as HTMLElement;
    expect(within(sessionCard).getByText("6% 使用中 · 残り 94%")).toBeTruthy();
    expect(within(sessionCard).getByText("公式 CLI テレメトリより取得")).toBeTruthy();
    expect(within(sessionCard).getByText("↻ リセットまで 1時間11分")).toBeTruthy();

    const weekly = screen.getByRole("meter", { name: "Weekly" });
    expect(within(weekly).getByText("36%")).toBeTruthy();
    expect(weekly.getAttribute("data-level")).toBe("ok");
    const weeklyCard = root().querySelector('[data-usage-window="weekly"]') as HTMLElement;
    expect(within(weeklyCard).getByText("36% 使用中 · 残り 64%")).toBeTruthy();

    const harness = screen.getByRole("meter", { name: "Harness Budget" });
    expect(harness.getAttribute("data-level")).toBe("danger");
    expect(within(harness).getByText("97%")).toBeTruthy();
    expect(within(root().querySelector('[data-usage-window="harness_cost"]') as HTMLElement).getByText("$0.97 / $1.00")).toBeTruthy();

    const observedCard = root().querySelector('[data-usage-window="5h"]') as HTMLElement;
    expect(observedCard.getAttribute("data-measure")).toBe("observed_window_only");
    const observed = within(observedCard).getByRole("img", { name: "Session (5h)" });
    expect(observed.getAttribute("data-level")).toBe("observed");
    expect(within(observed).getByText("2.5M")).toBeTruthy();
    expect(within(observed).getByText("トークン")).toBeTruthy();
    expect(within(observedCard).getByText("直近枠の実消費トークン数（公式残枠 API 未提供）")).toBeTruthy();
    expect(within(observedCard).getByText("↻ リセットまで 3日21時間")).toBeTruthy();
    expect(observedCard.textContent).not.toContain("/ 10M");
    expect(observedCard.textContent).not.toContain("%");
  });

  it("上限モード: 小数誤差を含む公式テレメトリ % を整数丸めで使用中・残り表示する", async () => {
    renderModal(
      {},
      usage({
        quota_windows: [
          {
            provider_id: "claude-cli",
            provider_display_name: "Claude Code",
            window_id: "5h",
            window_label: "セッション (5h)",
            measure_kind: "exact_limit",
            used_percent: 8.800000001,
            remaining_percent: 91.199999999,
            source_kind: "official_telemetry",
            used_value: 0,
            value_unit: "tokens",
            resets_at_ms: NOW + 90 * 60_000,
          },
          {
            provider_id: "claude-cli",
            provider_display_name: "Claude Code",
            window_id: "weekly",
            window_label: "週間 (7d)",
            measure_kind: "exact_limit",
            used_percent: 8.5,
            remaining_percent: 91.5,
            source_kind: "official_telemetry",
            used_value: 0,
            value_unit: "tokens",
          },
        ],
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "上限" }));
    expect((await screen.findAllByText("9% 使用中 · 残り 91%")).length).toBe(2);
    const card = root().querySelector('[data-usage-window="5h"]') as HTMLElement;
    expect(within(card).getByText("9% 使用中 · 残り 91%")).toBeTruthy();
    expect(within(card).getByText("9%")).toBeTruthy();
    expect(within(card).getByText("公式 CLI テレメトリより取得")).toBeTruthy();
    expect(within(card).getByText("↻ リセットまで 1時間30分")).toBeTruthy();
    expect(card.textContent).not.toContain("8.800000001");
    const weeklyCard = root().querySelector('[data-usage-window="weekly"]') as HTMLElement;
    expect(within(weeklyCard).getByText("9% 使用中 · 残り 91%")).toBeTruthy();
    expect(weeklyCard.textContent).not.toContain("残り 92%");
  });

  it("上限モード: 複数グループの AGY 公式テレメトリ 4 枠（100% 残り・リセット未設定と 56% 残り・リセットあり）を描画する", async () => {
    renderModal(
      {},
      usage({
        quota_windows: [
          {
            provider_id: "acp:agy",
            provider_display_name: "AGY (ACP)",
            window_id: "gemini-5h",
            window_label: "Gemini Models · 5h",
            measure_kind: "exact_limit",
            used_percent: 1,
            remaining_percent: 99,
            source_kind: "official_telemetry",
            used_value: 1,
            limit_value: 100,
            value_unit: "percent",
            resets_at_ms: NOW + 90 * 60_000,
          },
          {
            provider_id: "acp:agy",
            provider_display_name: "AGY (ACP)",
            window_id: "3p-5h",
            window_label: "Claude and GPT models · 5h",
            measure_kind: "exact_limit",
            used_percent: 0,
            remaining_percent: 100,
            source_kind: "official_telemetry",
            used_value: 0,
            limit_value: 100,
            value_unit: "percent",
          },
          {
            provider_id: "acp:agy",
            provider_display_name: "AGY (ACP)",
            window_id: "gemini-weekly",
            window_label: "Gemini Models · Weekly",
            measure_kind: "exact_limit",
            used_percent: 44,
            remaining_percent: 56,
            source_kind: "official_telemetry",
            used_value: 44,
            limit_value: 100,
            value_unit: "percent",
            resets_at_ms: NOW + (3 * 24 + 12) * 3_600_000,
          },
          {
            provider_id: "acp:agy",
            provider_display_name: "AGY (ACP)",
            window_id: "3p-weekly",
            window_label: "Claude and GPT models · Weekly",
            measure_kind: "exact_limit",
            used_percent: 0,
            remaining_percent: 100,
            source_kind: "official_telemetry",
            used_value: 0,
            limit_value: 100,
            value_unit: "percent",
          },
        ],
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "上限" }));
    const providerSection = (await screen.findByText("AGY (ACP)")).closest("[data-usage-provider]") as HTMLElement;
    expect(providerSection.getAttribute("data-usage-provider")).toBe("acp:agy");
    expect(providerSection.querySelectorAll(".nx-usage-limit")).toHaveLength(4);

    const unusedCard = providerSection.querySelector('[data-usage-window="3p-5h"]') as HTMLElement;
    expect(within(unusedCard).getByText("Claude and GPT models · 5h")).toBeTruthy();
    expect(within(unusedCard).getByRole("meter", { name: "Claude and GPT models · 5h" }).getAttribute("aria-valuenow")).toBe("0");
    expect(within(unusedCard).getByText("0% 使用中 · 残り 100%")).toBeTruthy();
    expect(within(unusedCard).getByText("公式 CLI テレメトリより取得")).toBeTruthy();
    expect(unusedCard.textContent).not.toContain("↻");

    const weeklyCard = providerSection.querySelector('[data-usage-window="gemini-weekly"]') as HTMLElement;
    expect(within(weeklyCard).getByText("Gemini Models · Weekly")).toBeTruthy();
    expect(within(weeklyCard).getByRole("meter", { name: "Gemini Models · Weekly" }).getAttribute("aria-valuenow")).toBe("44");
    expect(within(weeklyCard).getByText("44% 使用中 · 残り 56%")).toBeTruthy();
    expect(within(weeklyCard).getByText("公式 CLI テレメトリより取得")).toBeTruthy();
    expect(within(weeklyCard).getByText("↻ リセットまで 3日12時間")).toBeTruthy();
  });

  it("上限モード: context_window 枠は daemon が返しても一切描画しない", async () => {
    renderModal({ contextUsedTokens: 84_200 });
    await screen.findByText("$2,608.34");
    fireEvent.click(screen.getByRole("button", { name: "上限" }));
    expect(root().querySelector('[data-usage-window="context_window"]')).toBeNull();
    expect(screen.queryByRole("meter", { name: "Context" })).toBeNull();
    expect(screen.queryByText("コンテキスト使用率")).toBeNull();
    expect(screen.queryByText("120K / 200K")).toBeNull();
  });

  it("上限モード: 枠が無いとき（コンテキスト枠を補わない）は空の案内を表示する", async () => {
    renderModal({ contextUsedTokens: 84_200 }, usage());
    fireEvent.click(screen.getByRole("button", { name: "上限" }));
    expect(await screen.findByText("表示できる上限枠データはまだありません。")).toBeTruthy();
    expect(screen.queryByRole("meter")).toBeNull();
  });

  it("使用率の算出は used_percent → remaining_percent → exact_limit の used/limit の順に優先し、観測枠は null を返す", () => {
    const base = { provider_id: "p", provider_display_name: "P", window_label: "W", used_value: 50, value_unit: "tokens" } as const;
    expect(quotaUsedPercent({ ...base, window_id: "x", measure_kind: "exact_limit", used_percent: 6, remaining_percent: 10, limit_value: 100 })).toBe(6);
    expect(quotaUsedPercent({ ...base, window_id: "x", measure_kind: "exact_limit", used_percent: 140 })).toBe(100);
    expect(quotaUsedPercent({ ...base, window_id: "x", measure_kind: "exact_limit", remaining_percent: 64, limit_value: 100 })).toBe(36);
    expect(quotaUsedPercent({ ...base, window_id: "x", measure_kind: "exact_limit", limit_value: 200 })).toBe(25);
    expect(quotaUsedPercent({ ...base, window_id: "x", measure_kind: "exact_limit" })).toBeNull();
    expect(quotaUsedPercent({ ...base, window_id: "weekly", measure_kind: "observed_window_only", used_value: 25_000_000 })).toBeNull();
    expect(quotaUsedPercent({ ...base, window_id: "5h", measure_kind: "observed_window_only", used_percent: Number.NaN, used_value: 2_500_000 })).toBeNull();
    expect(
      quotaUsedPercent({
        provider_id: "codex",
        provider_display_name: "Codex",
        window_id: "h",
        window_label: "H",
        measure_kind: "exact_limit",
        used_value: 50,
        limit_value: Number.POSITIVE_INFINITY,
        value_unit: "tokens",
      }),
    ).toBeNull();
  });

  it("データが 0・空配列でもクラッシュや NaN を出さず、空の内訳案内を表示する", async () => {
    const first = renderModal({}, usage({ daily_series: [] }));
    await waitFor(() => expect(root().querySelector(".nx-usage-hero-value")?.textContent).toBe("$0.00"));
    expect(screen.getByText("この期間の使用量データはありません。")).toBeTruthy();
    expect(document.body.innerHTML).not.toContain("NaN");
    first.unmount();

    renderModal({}, usage({ daily_series: [day("2026-12-14", 0, 0, []), day("2026-12-15", 0, 0, [])] }));
    await waitFor(() => expect(root().querySelector(".nx-usage-hero-value")?.textContent).toBe("$0.00"));
    const chart = screen.getByRole("img", { name: "1 日ごとのコスト" });
    expect(chart.querySelectorAll(".nx-usage-stroke")).toHaveLength(1);
    expect(screen.getByText("この期間の使用量データはありません。")).toBeTruthy();
    expect(document.body.innerHTML).not.toContain("NaN");
  });

  it("取得エラーは内部値を出さずに共通サニタイザの文言で表示する", async () => {
    const rpc = vi.fn(async () => {
      throw new DaemonRpcError({ code: "internal_error", message: "sqlite: no such table at C:\\secret\\nexum.db" });
    });
    render(<UsageModal workspace={workspace} rpc={rpc as unknown as RpcCaller} onClose={() => {}} />);
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).not.toMatch(/sqlite|secret|internal_error/);
    expect(alert.textContent!.length).toBeGreaterThan(0);
  });

  it("整形・目盛り・段階の計算は境界・極端値・ゼロで安全に振る舞う", () => {
    expect(niceTicks(300)).toEqual([0, 100, 200, 300]);
    expect(niceTicks(471.48)).toEqual([0, 200, 400, 600]);
    expect(niceTicks(0)).toEqual([0]);
    expect(niceTicks(Number.NaN)).toEqual([0]);
    expect(niceTicks(1.6e308).every(Number.isFinite)).toBe(true);
    expect(niceTicks(1e-323).every(Number.isFinite)).toBe(true);
    expect([0, 74.9, 75, 89.9, 90, 100].map(usageLevel)).toEqual(["ok", "ok", "warn", "warn", "danger", "danger"]);
    expect([0, 0.5, 999, 4_500, 251_000_000, 1_980_000_000, 89_200_000_000, 999_600].map(formatCompact)).toEqual([
      "0",
      "1",
      "999",
      "4.5K",
      "251M",
      "1.98B",
      "89.2B",
      "1M",
    ]);
    expect([2_608_340_000, 0, 1_500, Number.NaN, Number.POSITIVE_INFINITY].map(formatMicroUsd)).toEqual([
      "$2,608.34",
      "$0.00",
      "$0.0015",
      "$0.00",
      "$0.00",
    ]);
    expect(formatRemaining(71 * 60_000, "ja")).toBe("1時間11分");
    expect(formatRemaining(93 * 3_600_000, "en")).toBe("3d 21h");
    expect(formatRemaining(-1, "ja")).toBeNull();
    expect(safeRatio(5, 0)).toBe(0);
    expect(cacheHitRate(bucket({ output_tokens: 10 }))).toBeNull();
    expect(totalTokens(bucket({ input_tokens: 1, cached_input_tokens: 2, cache_creation_input_tokens: 3, output_tokens: 4 }))).toBe(10);
  });

  it("初回コールドオープン時は RPC 完了前でもスケルトン UI を描画し、空画面を出さない", async () => {
    const pending = deferred<UsageSummaryResult>();
    const rpc = vi.fn().mockReturnValue(pending.promise);
    render(<UsageModal workspace={workspace} activeSessionId="s1" rpc={rpc as unknown as RpcCaller} onClose={() => {}} />);

    const skeleton = root().querySelector('[data-usage-skeleton="true"]') as HTMLElement | null;
    expect(skeleton).not.toBeNull();
    expect(skeleton?.getAttribute("aria-busy")).toBe("true");
    expect(skeleton?.querySelectorAll(".nx-usage-skel-card")).toHaveLength(5);

    // 上限タブへ切り替えると上限カード用スケルトンを表示する
    fireEvent.click(screen.getByRole("button", { name: "上限" }));
    const limitsSkeleton = root().querySelector('[data-usage-skeleton="true"]') as HTMLElement | null;
    expect(limitsSkeleton?.querySelectorAll(".nx-usage-skel-limit")).toHaveLength(4);

    await act(async () => pending.resolve(dashboard()));
    expect(root().querySelector('[data-usage-skeleton="true"]')).toBeNull();
  });

  it("再オープン時は SWR キャッシュを 0ms で即時描画しつつバックグラウンド再検証し、手動更新は force_refresh: true を送る", async () => {
    const first = renderModal({}, dashboard());
    expect(await screen.findByText("$2,608.34")).toBeTruthy();
    first.unmount();

    const revalidate = deferred<UsageSummaryResult>();
    const rpc2 = vi.fn().mockReturnValueOnce(revalidate.promise);
    render(<UsageModal workspace={workspace} activeSessionId="s1" rpc={rpc2 as unknown as RpcCaller} onClose={() => {}} />);

    // RPC 未完了でもキャッシュ済みサマリが即座に描画され、スケルトンは出ない
    expect(screen.getByText("$2,608.34")).toBeTruthy();
    expect(root().querySelector('[data-usage-skeleton="true"]')).toBeNull();
    expect(root().getAttribute("data-refreshing")).toBe("true");

    const updated = dashboard();
    updated.window_totals = { ...updated.window_totals, total_cost_microdollars: 3_123_450_000 };
    await act(async () => revalidate.resolve(updated));
    expect(screen.getByText("$3,123.45")).toBeTruthy();
    expect(root().getAttribute("data-refreshing")).toBeNull();

    // 手動更新ボタンは force_refresh: true を送信する
    rpc2.mockResolvedValueOnce(updated);
    fireEvent.click(screen.getByRole("button", { name: "再読み込み" }));
    await waitFor(() =>
      expect(rpc2).toHaveBeenLastCalledWith("usage.summary", {
        period: "30d",
        tz_offset_minutes: new Date().getTimezoneOffset(),
        workspace_id: "ws1",
        session_id: "s1",
        force_refresh: true,
      }),
    );
  });

  it("別ワークスペースへ切り替えたとき未キャッシュなら旧データを消してスケルトンを描画する", async () => {
    const ws2: WorkspaceRecord = { ...workspace, workspace_id: "ws2", name: "repo2", root_path: "/repo2" };
    const ws2Pending = deferred<UsageSummaryResult>();
    const rpc = vi.fn().mockResolvedValueOnce(dashboard()).mockReturnValueOnce(ws2Pending.promise);

    const view = render(<UsageModal workspace={workspace} activeSessionId="s1" rpc={rpc as unknown as RpcCaller} onClose={() => {}} />);
    expect(await screen.findByText("$2,608.34")).toBeTruthy();

    view.rerender(<UsageModal workspace={ws2} activeSessionId="s1" rpc={rpc as unknown as RpcCaller} onClose={() => {}} />);

    // 旧ワークスペースの値が残らずスケルトンに切り替わる
    await waitFor(() => expect(root().querySelector('[data-usage-skeleton="true"]')).not.toBeNull());
    expect(screen.queryByText("$2,608.34")).toBeNull();

    const ws2Result = dashboard();
    ws2Result.window_totals = { ...ws2Result.window_totals, total_cost_microdollars: 123_450_000 };
    await act(async () => ws2Pending.resolve(ws2Result));
    expect(screen.getByText("$123.45")).toBeTruthy();
    expect(root().querySelector('[data-usage-skeleton="true"]')).toBeNull();
  });

  it("コールドオープン後の保留中フォローアップタイマーは手動 force_refresh でキャンセルされる", async () => {
    vi.useFakeTimers();
    try {
      const noTelemetry = usage({
        window_totals: { ...dashboard().window_totals, total_cost_microdollars: 10_000_000 },
        quota_windows: [],
      });
      const liveForced = usage({
        window_totals: { ...dashboard().window_totals, total_cost_microdollars: 55_000_000 },
        quota_windows: [],
      });
      const rpc = vi.fn().mockResolvedValueOnce(noTelemetry).mockResolvedValueOnce(liveForced);

      render(<UsageModal workspace={workspace} activeSessionId="s1" rpc={rpc as unknown as RpcCaller} onClose={() => {}} />);

      // 初回コールド取得が完了し、公式テレメトリ未取得のためフォローアップタイマーが予約される
      await act(async () => {
        await Promise.resolve();
      });
      expect(rpc).toHaveBeenCalledTimes(1);
      expect(screen.getByText("$10.00")).toBeTruthy();

      // タイマー発火前に手動更新（force_refresh: true）を実行
      fireEvent.click(screen.getByRole("button", { name: "再読み込み" }));
      await act(async () => {
        await Promise.resolve();
      });
      expect(rpc).toHaveBeenCalledTimes(2);
      expect(rpc).toHaveBeenLastCalledWith(
        "usage.summary",
        expect.objectContaining({ force_refresh: true }),
      );
      expect(screen.getByText("$55.00")).toBeTruthy();

      // フォローアップ遅延（4s）を超えて時間を進めても重複 load(false) は発火しない
      await act(async () => {
        vi.advanceTimersByTime(5_000);
        await Promise.resolve();
      });
      expect(rpc).toHaveBeenCalledTimes(2);
      expect(screen.getByText("$55.00")).toBeTruthy();
    } finally {
      vi.useRealTimers();
    }
  });

  it("他プロバイダが公式枠を返していても一部がフォールバック中ならコールド時に 1 回だけフォローアップ再取得する", async () => {
    vi.useFakeTimers();
    try {
      const partialWarm = usage({
        quota_windows: [
          {
            provider_id: "acp:codex",
            provider_display_name: "Codex",
            window_id: "primary",
            window_label: "セッション (5h)",
            measure_kind: "exact_limit",
            used_percent: 5,
            remaining_percent: 95,
            source_kind: "official_telemetry",
            used_value: 5,
            limit_value: 100,
            value_unit: "percent",
          },
          {
            provider_id: "acp:agy",
            provider_display_name: "AGY (ACP)",
            window_id: "5h",
            window_label: "セッション (5h)",
            measure_kind: "observed_window_only",
            source_kind: "observed_fallback",
            used_value: 0,
            value_unit: "tokens",
          },
        ],
      });
      const fullyWarm = usage({
        quota_windows: [
          ...partialWarm.quota_windows.slice(0, 1),
          {
            provider_id: "acp:agy",
            provider_display_name: "AGY (ACP)",
            window_id: "gemini-models:gemini-5h",
            window_label: "Gemini Models · 5h",
            measure_kind: "exact_limit",
            used_percent: 10,
            remaining_percent: 90,
            source_kind: "official_telemetry",
            used_value: 10,
            limit_value: 100,
            value_unit: "percent",
          },
        ],
      });
      const rpc = vi.fn().mockResolvedValueOnce(partialWarm).mockResolvedValueOnce(fullyWarm);

      render(<UsageModal workspace={workspace} activeSessionId="s1" rpc={rpc as unknown as RpcCaller} onClose={() => {}} />);
      fireEvent.click(screen.getByRole("button", { name: "上限" }));
      await act(async () => {
        await Promise.resolve();
      });
      expect(rpc).toHaveBeenCalledTimes(1);

      await act(async () => {
        vi.advanceTimersByTime(4_100);
        await Promise.resolve();
      });
      expect(rpc).toHaveBeenCalledTimes(2);
      expect(screen.getByText("Gemini Models · 5h")).toBeTruthy();
      expect(screen.getByText("10% 使用中 · 残り 90%")).toBeTruthy();

      // 2 回目のフォローアップは発火しない
      await act(async () => {
        vi.advanceTimersByTime(10_000);
        await Promise.resolve();
      });
      expect(rpc).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("初回起動直後の遅延ロードでもオーバーレイ用 CSS（remote-pwa.css）が usage-modal.css より先に読み込まれる", () => {
    const baseCssIdx = usageModalSource.indexOf('import "../views/remote-pwa.css"');
    const localCssIdx = usageModalSource.indexOf('import "./usage-modal.css"');
    expect(baseCssIdx).toBeGreaterThanOrEqual(0);
    expect(localCssIdx).toBeGreaterThan(baseCssIdx);
  });
});
