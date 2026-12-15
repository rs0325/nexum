import type { SessionSummary, UsageMetricsBucket, UsageSummaryResult, WorkspaceRecord } from "@nexum/rpc-types";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import "../i18n";
import { cacheHitRate, contextLevel, safeRatio, totalTokens } from "../right-pane/UsageQuotaTab";
import UsageModalDefault, { UsageModal, type UsageModalProps } from "./UsageModal";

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
    captured_at_ms: 0,
    global: {
      today: bucket({ input_tokens: 100 }),
      this_month: bucket({ input_tokens: 1_000 }),
      all_time: bucket({ input_tokens: 4_000, estimated_cost_usd: 3 }),
    },
    workspace: {
      today: bucket({ input_tokens: 50, output_tokens: 50 }),
      this_month: bucket({ input_tokens: 200 }),
      all_time: bucket({ input_tokens: 400 }),
    },
    active_session: {
      session_id: "s1",
      workspace_id: "ws1",
      title: "アクティブ",
      driver_id: "claude-code",
      auth_layer: "plan_cli",
      model_label: "claude-opus-4-6",
      metrics: bucket({ input_tokens: 200, cached_input_tokens: 600, cache_creation_input_tokens: 200, output_tokens: 1_000 }),
      compaction_count: 0,
    },
    top_sessions: [
      {
        session_id: "s1",
        workspace_id: "ws1",
        title: "アクティブ",
        driver_id: "claude-code",
        auth_layer: "plan_cli",
        model_label: "claude-opus-4-6",
        metrics: bucket({ input_tokens: 800, output_tokens: 200 }),
        compaction_count: 0,
      },
      {
        session_id: "s2",
        workspace_id: "ws2",
        title: "別セッション",
        driver_id: "codex",
        auth_layer: "api_key_or_iam",
        model_label: "gpt-5",
        metrics: bucket({ input_tokens: 250, estimated_cost_usd: 0.5 }),
        compaction_count: 0,
      },
    ],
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

function renderModal(overrides: Partial<UsageModalProps> = {}, result: UsageSummaryResult = usage()) {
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

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("UsageModal", () => {
  it("遅延チャンク署名・default export を持ち、Escape で閉じる", async () => {
    expect(UsageModalDefault).toBe(UsageModal);
    const { container, onClose, rpc } = renderModal();
    expect(screen.getByRole("dialog", { name: "使用量・上限" })).toBeTruthy();
    expect(container.ownerDocument.querySelector('[data-usage-modal-root="true"]')).not.toBeNull();
    await waitFor(() => expect(rpc).toHaveBeenCalledWith("usage.summary", expect.objectContaining({ session_id: "s1" })));
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("トークン構成比を SVG 積層バーで描き、キャッシュ有効率をリングで示す", async () => {
    renderModal();
    const bar = await screen.findByRole("img", { name: "トークン構成比" });
    const widths = Object.fromEntries(
      Array.from(bar.querySelectorAll("rect[data-segment]")).map((rect) => [rect.getAttribute("data-segment"), Number(rect.getAttribute("width"))]),
    );
    expect(widths).toEqual({ new_input: 10, cached_read: 30, cache_write: 10, output: 50 });
    expect(Number(bar.querySelector('[data-segment="output"]')!.getAttribute("x"))).toBe(50);
    const ring = screen.getByRole("progressbar", { name: "キャッシュ有効率" });
    expect(ring.getAttribute("aria-valuenow")).toBe("60");
    expect(within(ring).getByText("60%")).toBeTruthy();
  });

  it("期間比較の縦棒は最大値比の高さで描き、全期間 0 でも NaN を出さない", async () => {
    const { container, unmount } = renderModal({ activeSessionId: null });
    const chart = await screen.findByRole("img", { name: "期間比較" });
    const heights = Array.from(chart.querySelectorAll(".nx-usage-column")).map((rect) => Number(rect.getAttribute("height")));
    expect(heights).toEqual([24, 48, 96]);
    expect(within(chart).getByText("今日")).toBeTruthy();
    expect(container.ownerDocument.querySelector('[data-scope="workspace"]')).not.toBeNull();
    unmount();

    const zero = { today: bucket(), this_month: bucket(), all_time: bucket() };
    renderModal({ activeSessionId: null }, usage({ global: zero, workspace: zero, top_sessions: [] }));
    const empty = await screen.findByRole("img", { name: "期間比較" });
    expect(Array.from(empty.querySelectorAll(".nx-usage-column")).map((rect) => rect.getAttribute("height"))).toEqual(["0", "0", "0"]);
    expect(document.body.innerHTML).not.toContain("NaN");
    expect(screen.getByText("使用量データはまだありません。")).toBeTruthy();
  });

  it("コンテキスト使用率をモデル上限から算出し、75%/90% で段階を変え、未取得・上限不明時は % を出さない", async () => {
    const first = renderModal({ contextUsedTokens: 84_200 });
    const gauge = await screen.findByRole("progressbar", { name: "コンテキスト使用率" });
    expect(gauge.getAttribute("data-level")).toBe("ok");
    expect(within(gauge).getByText("42%")).toBeTruthy();
    expect(within(gauge).getByText("84.2k / 200k")).toBeTruthy();
    first.unmount();

    const over = renderModal({ contextUsedTokens: 190_000 });
    expect((await screen.findByRole("progressbar", { name: "コンテキスト使用率" })).getAttribute("data-level")).toBe("over");
    over.unmount();

    const missing = renderModal();
    expect(await screen.findByText("コンテキスト使用量はまだ取得できません。")).toBeTruthy();
    missing.unmount();

    const unknownModel = usage();
    unknownModel.active_session = { ...unknownModel.active_session!, model_label: "my-local-model" };
    renderModal({ sessions: [], contextUsedTokens: 84_200 }, unknownModel);
    expect(await screen.findByText("コンテキスト使用率 84.2k tok")).toBeTruthy();
    expect(screen.queryByRole("progressbar", { name: "コンテキスト使用率" })).toBeNull();
  });

  it("セッション別ランキングを最大値比の横棒・モデル＋Effort 付きで表示し、クリックでセッションを開いて閉じる", async () => {
    const onOpenSession = vi.fn();
    const { container, onClose } = renderModal({ onOpenSession });
    await screen.findByText("別セッション");
    const row = (id: string) => container.ownerDocument.querySelector(`[data-usage-session="${id}"]`) as HTMLElement;
    const width = (id: string) => Number(row(id).querySelector(".nx-usage-hbar-value")!.getAttribute("width"));
    expect(width("s1")).toBe(100);
    expect(width("s2")).toBe(25);
    expect(within(row("s1")).getByText("Claude Opus 4.6 · High")).toBeTruthy();
    expect(within(row("s2")).getByText("GPT-5")).toBeTruthy();
    expect(row("s2").querySelector('[data-model-brand="openai"]')).not.toBeNull();

    fireEvent.click(within(row("s2")).getByRole("button", { name: /別セッション/ }));
    expect(onOpenSession).toHaveBeenCalledWith("s2", "ws2");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("onOpenSession 未指定時はランキング行をボタンにしない", async () => {
    const { container } = renderModal();
    await screen.findByText("別セッション");
    const row = container.ownerDocument.querySelector('[data-usage-session="s2"]') as HTMLElement;
    expect(within(row).queryByRole("button")).toBeNull();
  });

  it("グラフ計算はゼロ・非有限値で安全に 0 または null を返す", () => {
    expect(safeRatio(5, 0)).toBe(0);
    expect(safeRatio(5, Number.NaN)).toBe(0);
    expect(safeRatio(15, 10)).toBe(1);
    expect(cacheHitRate(bucket({ output_tokens: 10 }))).toBeNull();
    expect(totalTokens(bucket({ input_tokens: 1, cached_input_tokens: 2, cache_creation_input_tokens: 3, output_tokens: 4 }))).toBe(10);
    expect([74, 75, 89, 90].map(contextLevel)).toEqual(["ok", "warn", "warn", "over"]);
  });
});
