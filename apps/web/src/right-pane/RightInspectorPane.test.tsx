import type {
  GithubSummaryResult,
  NormalizedAgentEvent,
  SessionSummary,
  UsageMetricsBucket,
  UsageSummaryResult,
  WorkflowRunDetail,
  WorkspaceRecord,
} from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import "../browser/desktopBrowserBridge";
import { applyAgentEventsBatch, emptyTimeline, type SessionTimeline } from "../core-store";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import {
  getOpenViewsState,
  minimizeViews,
  openBrowserView,
  openFileView,
  resetOpenViews,
} from "../open-views/openViewsStore";
import "../i18n";
import { GithubInspectorTab, safeExternalUrl } from "./GithubInspectorTab";
import RightInspectorPane, { type RightInspectorPaneProps } from "./RightInspectorPane";
import {
  getRightPanePrefs,
  LEFT_PANE_OPEN_KEY,
  RIGHT_PANE_OPEN_KEY,
  RIGHT_PANE_PREFS_KEY,
  resetRightPanePrefsForTests,
  setLeftPaneOpen,
  setRightPaneOpen,
  setSectionCollapsed,
  toggleRightPane,
} from "./rightPanePrefs";
import {
  extractTimelineSubagentsAndTasks,
  formatElapsed,
  sessionFamilyIds,
  SubagentsTasksSection,
} from "./SubagentsTasksSection";
import type { RightPaneActions } from "./types";
import { gaugeLevel, periodStarts, UsageQuotaTab } from "./UsageQuotaTab";

type TimedEvent = NormalizedAgentEvent & { at?: number };

const NOW = Date.UTC(2026, 11, 15, 3, 0, 0);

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

function session(overrides: Partial<SessionSummary>): SessionSummary {
  return {
    session_id: "s",
    workspace_id: "ws1",
    driver_id: "claude-code",
    title: "セッション",
    status: "idle",
    target: { kind: "local" },
    sort_order: 0,
    project_sort_order: 0,
    created_at_ms: NOW - 60_000,
    updated_at_ms: NOW - 60_000,
    ...overrides,
  } as SessionSummary;
}

function run(overrides: Partial<WorkflowRunDetail>): WorkflowRunDetail {
  return {
    workflow_run_id: "run",
    workspace_id: "ws1",
    harness_name: "h",
    workflow_id: "wf",
    display_name: "ワークフロー",
    goal_prompt: "",
    status: "running",
    stages: [],
    created_at_ms: NOW - 10_000,
    updated_at_ms: NOW - 10_000,
    ...overrides,
  };
}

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

function githubReady(overrides: Partial<GithubSummaryResult> = {}): GithubSummaryResult {
  return {
    status: "ready",
    repo_slug: "owner/repo",
    issues: [
      {
        number: 12,
        title: "右ペインを追加",
        state: "OPEN",
        url: "https://github.com/owner/repo/issues/12",
        labels: [{ name: "type: feature", color: "a2eeef" }],
        milestone_title: "v1.5",
        updated_at: "2026-12-01T00:00:00Z",
      },
      {
        number: 13,
        title: "危険なリンク",
        state: "OPEN",
        url: "javascript:alert(1)",
        labels: [],
        updated_at: "2026-12-01T00:00:00Z",
      },
    ],
    milestones: [{ number: 1, title: "v1.5", state: "open", open_issues: 1, closed_issues: 3 }],
    available_labels: ["type: feature", "type: bug"],
    cached: false,
    fetched_at_ms: NOW,
    ...overrides,
  };
}

function usageResult(): UsageSummaryResult {
  return {
    captured_at_ms: NOW,
    global: {
      today: bucket({ input_tokens: 100 }),
      this_month: bucket({ input_tokens: 2000 }),
      all_time: bucket({ input_tokens: 30000, estimated_cost_usd: 1.5 }),
    },
    workspace: {
      today: bucket({ input_tokens: 10, output_tokens: 5 }),
      this_month: bucket({ input_tokens: 200 }),
      all_time: bucket({ input_tokens: 3000, unpriced_tokens: 42 }),
    },
    active_session: {
      session_id: "s-active",
      workspace_id: "ws1",
      title: "アクティブ",
      driver_id: "nexum-harness",
      auth_layer: "api_key_or_iam",
      model_label: "claude-sonnet",
      metrics: bucket({ input_tokens: 777, turn_count: 9 }),
      compaction_count: 0,
      budget_gauge: {
        harness_name: "default",
        limits_configured: true,
        turns: { used: 9, limit: 10, remaining: 1, ratio: 0.9 },
        cost_usd: { used: 2.5, limit: 2, remaining: -0.5, ratio: 1.25 },
        input_tokens: { used: 777, limit: 10000, remaining: 9223, ratio: 0.0777 },
      },
    },
    top_sessions: [
      {
        session_id: "s-active",
        workspace_id: "ws1",
        title: "アクティブ",
        driver_id: "nexum-harness",
        auth_layer: "api_key_or_iam",
        model_label: "gpt-5",
        metrics: bucket({ input_tokens: 777, estimated_cost_usd: 0.12 }),
        compaction_count: 0,
      },
    ],
    quota_notes: [
      {
        driver_or_provider_id: "claude-code",
        display_name: "Claude Code",
        auth_layer: "plan_cli",
        configured: true,
        pricing_available: false,
        quota_note_kind: "plan_cli_managed",
      },
    ],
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
  };
}

function makeActions(): { [K in keyof RightPaneActions]: ReturnType<typeof vi.fn> } & RightPaneActions {
  return {
    openPanel: vi.fn(),
    requestNewSession: vi.fn(),
    createWorktree: vi.fn(async () => undefined),
    removeWorktree: vi.fn(async () => undefined),
    createTerminal: vi.fn(async () => ({
      pty_id: "pty-new",
      workspace_id: "ws1",
      cwd: "/repo",
      shell: "/bin/bash",
      cols: 80,
      rows: 24,
      alive: true,
      created_at_ms: NOW,
    })),
    killTerminal: vi.fn(async () => undefined),
    deleteTerminal: vi.fn(async () => undefined),
    stopSession: vi.fn(async () => undefined),
    cancelWorkflow: vi.fn(async () => undefined),
  } as never;
}

function renderPane(overrides: Partial<RightInspectorPaneProps> = {}) {
  const actions = makeActions();
  const rpc = vi.fn();
  const props: RightInspectorPaneProps = {
    workspace,
    activeSessionId: "parent",
    worktrees: [
      { path: "/repo", branch: "develop", is_main: true, is_bare: false, is_detached: false },
      { path: "/wt/feature-1", branch: "feature/issue-1", is_main: false, is_bare: false, is_detached: false },
    ],
    terminals: [
      {
        info: { pty_id: "pty-a", workspace_id: "ws1", session_id: "parent", cwd: "/repo", shell: "/bin/zsh", cols: 80, rows: 24, alive: true, created_at_ms: 1 },
        exited: false,
      },
      {
        info: { pty_id: "pty-b", workspace_id: "ws1", session_id: "parent", cwd: "/repo", shell: "/bin/bash", cols: 80, rows: 24, alive: false, created_at_ms: 2 },
        exited: true,
      },
      {
        info: { pty_id: "pty-other", workspace_id: "ws1", session_id: "other-root", cwd: "/repo", shell: "/bin/fish", cols: 80, rows: 24, alive: true, created_at_ms: 3 },
        exited: false,
      },
      {
        info: { pty_id: "pty-none", workspace_id: "ws1", cwd: "/repo", shell: "/bin/nu", cols: 80, rows: 24, alive: true, created_at_ms: 4 },
        exited: false,
      },
    ],
    sessions: [
      session({ session_id: "parent", title: "親", worktree_path: "/wt/feature-1", workflow_run_id: "run-2" }),
      session({
        session_id: "child-run",
        parent_session_id: "parent",
        title: "子エージェント",
        status: "running",
        driver_id: "codex",
        model_override: "gpt-5",
        reasoning_effort: "high",
        last_turn_started_at_ms: NOW - 29_000,
      }),
      session({ session_id: "child-old", parent_session_id: "parent", title: "古い子", status: "stopped" }),
      session({ session_id: "grandchild", parent_session_id: "child-run", title: "孫", status: "idle" }),
      session({ session_id: "other-root", title: "別セッション" }),
      session({ session_id: "other-child", parent_session_id: "other-root", title: "別の子", status: "running" }),
    ],
    workflowRuns: [
      run({
        workflow_run_id: "run-1",
        stages: [
          {
            stage_id: "build",
            display_name: "ビルド",
            stage_kind: "agent",
            driver_id: "claude-code",
            status: "running",
            depends_on: [],
            session_id: "grandchild",
            started_at_ms: NOW - 134_000,
            updated_at_ms: NOW,
          },
        ],
      }),
      run({ workflow_run_id: "run-2", display_name: "完了済み WF", status: "completed", finished_at_ms: NOW - 1000 }),
      run({
        workflow_run_id: "run-other",
        display_name: "別 WF",
        stages: [
          {
            stage_id: "x",
            display_name: "別ステージ",
            stage_kind: "agent",
            driver_id: "codex",
            status: "running",
            depends_on: [],
            session_id: "other-child",
            started_at_ms: NOW - 1000,
            updated_at_ms: NOW,
          },
        ],
      }),
    ],
    rpc: rpc as unknown as RpcCaller,
    actions,
    onClose: vi.fn(),
    ...overrides,
  };
  const view = render(<RightInspectorPane {...props} />);
  return { ...view, actions, rpc, props };
}

const runningParent = session({ session_id: "p", status: "running" });

function requested(callId: string, toolName: string, args: unknown, at = NOW): TimedEvent {
  return {
    kind: "tool_call_requested",
    turn_id: "t1",
    call_id: callId,
    tool_name: toolName,
    arguments_json: JSON.stringify(args),
    at,
  };
}

function completed(callId: string, at = NOW, summary?: string): TimedEvent {
  return { kind: "tool_call_completed", turn_id: "t1", call_id: callId, is_error: false, summary, at };
}

function timelineOf(events: TimedEvent[]): SessionTimeline {
  return applyAgentEventsBatch(emptyTimeline(), [
    { seqId: 1, event: { kind: "turn_started", turn_id: "t1" }, timestampMs: NOW - 120_000 },
    ...events.map((event, index) => ({ seqId: index + 2, event, timestampMs: event.at ?? NOW })),
  ]);
}

function renderTimeline(events: TimedEvent[]) {
  return renderPane({ activeSessionId: "p", sessions: [runningParent], workflowRuns: [], activeTimeline: timelineOf(events) });
}

const taskStatusOf = (title: string) => screen.getByText(title).closest("[data-task-status]")?.getAttribute("data-task-status");
const pillOf = (container: HTMLElement) =>
  container.querySelector('[data-section="subagents"] > .nx-ri-section-header .nx-ri-pill')?.textContent;

function renderGithub(rpc = vi.fn(async () => githubReady()), onOpenUrl?: (url: string) => void) {
  const actions = makeActions();
  const view = render(
    <GithubInspectorTab workspace={workspace} rpc={rpc as unknown as RpcCaller} actions={actions} onOpenUrl={onOpenUrl} />,
  );
  return { ...view, actions, rpc };
}

function renderUsage(overrides: Partial<Parameters<typeof UsageQuotaTab>[0]> = {}) {
  const rpc = vi.fn(async () => usageResult());
  const view = render(
    <UsageQuotaTab workspace={workspace} activeSessionId="s-active" rpc={rpc as unknown as RpcCaller} {...overrides} />,
  );
  return { ...view, rpc };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

function issueOnly(title: string): GithubSummaryResult {
  return githubReady({
    issues: [{ number: 1, title, state: "OPEN", url: "https://github.com/o/r/issues/1", labels: [], updated_at: "" }],
  });
}

function usageWithSession(inputTokens: number): UsageSummaryResult {
  const base = usageResult();
  return { ...base, active_session: { ...base.active_session!, metrics: bucket({ input_tokens: inputTokens }) } };
}

beforeEach(() => {
  localStorage.clear();
  resetRightPanePrefsForTests();
});

const scopeSections = (container: HTMLElement, scope: "shared" | "session") =>
  Array.from(container.querySelectorAll(`.nx-ri-scope-group[data-scope="${scope}"] > .nx-ri-section`)).map((el) =>
    el.getAttribute("data-section"),
  );
const sectionBody = (container: HTMLElement, section: string) =>
  container.querySelector(`[data-section="${section}"] > .nx-collapsible`) as HTMLElement;

afterEach(() => {
  cleanup();
  resetOpenViews();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("rightPanePrefs", () => {
  it("左右ペイン開閉・折りたたみ状態を localStorage へ永続化して再読込で復元する", () => {
    expect(getRightPanePrefs()).toEqual({ leftOpen: true, rightOpen: false, collapsed: {} });
    const before = getRightPanePrefs();
    expect(getRightPanePrefs()).toBe(before);

    setLeftPaneOpen(false);
    toggleRightPane();
    setSectionCollapsed("terminals", true);

    expect(localStorage.getItem(LEFT_PANE_OPEN_KEY)).toBe("false");
    expect(localStorage.getItem(RIGHT_PANE_OPEN_KEY)).toBe("true");
    expect(JSON.parse(localStorage.getItem(RIGHT_PANE_PREFS_KEY) ?? "{}")).toEqual({
      collapsed: { terminals: true },
    });

    resetRightPanePrefsForTests();
    expect(getRightPanePrefs()).toEqual({
      leftOpen: false,
      rightOpen: true,
      collapsed: { terminals: true },
    });
  });

  it("旧版が保存した tab を含む設定 JSON から折りたたみ状態だけを引き継ぐ", () => {
    localStorage.setItem(RIGHT_PANE_OPEN_KEY, "true");
    localStorage.setItem(RIGHT_PANE_PREFS_KEY, JSON.stringify({ tab: "usage", collapsed: { worktrees: true, bogus: "x" } }));
    resetRightPanePrefsForTests();
    expect(getRightPanePrefs()).toEqual({ leftOpen: true, rightOpen: true, collapsed: { worktrees: true } });

    setSectionCollapsed("terminals", true);
    expect(JSON.parse(localStorage.getItem(RIGHT_PANE_PREFS_KEY) ?? "{}")).toEqual({
      collapsed: { worktrees: true, terminals: true },
    });
  });

  it("pastAgents は localStorage への永続化対象から除外し、過去の保存値が残っていても読み込まない", () => {
    localStorage.setItem(
      RIGHT_PANE_PREFS_KEY,
      JSON.stringify({ collapsed: { pastAgents: false, worktrees: true } }),
    );
    resetRightPanePrefsForTests();
    expect(getRightPanePrefs().collapsed).toEqual({ worktrees: true });

    setSectionCollapsed("pastAgents", false);
    expect(JSON.parse(localStorage.getItem(RIGHT_PANE_PREFS_KEY) ?? "{}")).toEqual({
      collapsed: { worktrees: true },
    });
  });

  it("localStorage の読み書き例外と破損 JSON でも既定値で動作する", () => {
    localStorage.setItem(RIGHT_PANE_PREFS_KEY, "{broken");
    resetRightPanePrefsForTests();
    expect(getRightPanePrefs()).toEqual({ leftOpen: true, rightOpen: false, collapsed: {} });

    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("denied");
    });
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("quota");
    });
    resetRightPanePrefsForTests();
    expect(getRightPanePrefs()).toMatchObject({ leftOpen: true, rightOpen: false });
    expect(() => setRightPaneOpen(true)).not.toThrow();
    expect(getRightPanePrefs().rightOpen).toBe(true);
  });

  it("window.localStorage の getter 自体が例外を投げても既定値で動作する", () => {
    vi.spyOn(window, "localStorage", "get").mockImplementation(() => {
      throw new Error("SecurityError");
    });
    expect(() => resetRightPanePrefsForTests()).not.toThrow();
    expect(getRightPanePrefs()).toMatchObject({ leftOpen: true, rightOpen: false });
    expect(() => setSectionCollapsed("issues", true)).not.toThrow();
    expect(getRightPanePrefs().collapsed).toEqual({ issues: true });
  });
});

describe("RightInspectorPane", () => {
  it("遅延チャンク署名を持ち、タブを持たず「このセッション」ゾーンの 3 セクションに専念し、閉じるボタンで onClose を呼ぶ", () => {
    const { container, props, rpc } = renderPane();
    expect(container.querySelector("[data-right-inspector-root]")).not.toBeNull();
    expect(screen.queryByRole("tablist")).toBeNull();
    expect(screen.getByRole("heading", { name: "インスペクター" })).toBeTruthy();
    expect(container.querySelector('[data-scope="shared"]')).toBeNull();
    expect(container.querySelector(".nx-ri-scope-divider")).toBeNull();
    const label = container.querySelector('[data-scope="session"] > .nx-ri-scope-label') as HTMLElement;
    expect(label.textContent).toBe("このセッション親");
    expect(within(label).getByText("親").className).toBe("nx-ri-scope-name");
    expect(scopeSections(container, "session")).toEqual(["worktrees", "terminals", "subagents"]);
    expect(rpc).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "右ペインの表示を切り替え" }));
    expect(props.onClose).toHaveBeenCalledTimes(1);
  });

  it("ワークツリーを折りたたみ、右クリックメニューから差分・新規ターミナル・削除を実行する", async () => {
    vi.spyOn(window, "confirm").mockReturnValue(true);
    const { actions } = renderPane();
    const toggle = screen.getByRole("button", { name: /^Worktree\s*2$/ });
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByText("main")).toBeTruthy();
    const rows = Array.from(document.querySelectorAll('[data-section="worktrees"] .nx-ri-row'));
    expect(rows[0].getAttribute("data-session-worktree")).toBe("true");
    expect(rows[0].getAttribute("aria-current")).toBe("true");
    expect(within(rows[0] as HTMLElement).getByText("feature/issue-1")).toBeTruthy();
    expect(rows[1].hasAttribute("data-session-worktree")).toBe(false);

    fireEvent.contextMenu(screen.getByText("develop"));
    expect((screen.getByRole("menuitem", { name: "repo を削除" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("menuitem", { name: "差分を開く" }));
    expect(actions.openPanel).toHaveBeenCalledWith("ws1", { kind: "diff", workspaceId: "ws1", worktreePath: "/repo" });

    fireEvent.contextMenu(screen.getByText("feature/issue-1"));
    fireEvent.click(screen.getByRole("menuitem", { name: "このワークツリーで新規ターミナル" }));
    await waitFor(() =>
      expect(actions.openPanel).toHaveBeenCalledWith("ws1", { kind: "pty", ptyId: "pty-new" }),
    );
    expect(actions.createTerminal).toHaveBeenCalledWith({
      workspace_id: "ws1",
      session_id: "parent",
      cwd: "/wt/feature-1",
      cols: 80,
      rows: 24,
    });

    fireEvent.click(screen.getByRole("button", { name: "feature/issue-1 の操作" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "feature-1 を削除" }));
    await waitFor(() => expect(actions.removeWorktree).toHaveBeenCalledWith("ws1", "/wt/feature-1"));

    const body = sectionBody(document.body, "worktrees");
    const chevron = toggle.querySelector(".nx-collapsible-chevron") as HTMLElement;
    expect(body.getAttribute("data-open")).toBe("true");
    expect(chevron.getAttribute("data-open")).toBe("true");
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(body.getAttribute("data-open")).toBe("false");
    expect(body.getAttribute("aria-hidden")).toBe("true");
    expect(body.hasAttribute("inert")).toBe(true);
    expect(chevron.getAttribute("data-open")).toBe("false");
    expect(toggle.getAttribute("aria-controls")).toBe(body.id);
    expect(getRightPanePrefs().collapsed.worktrees).toBe(true);
    fireEvent.click(toggle);
    expect(body.getAttribute("data-open")).toBe("true");
    expect(body.hasAttribute("inert")).toBe(false);
  });

  it("ターミナルはアクティブセッションのものだけを表示し、+ で session_id 付きで作成する", async () => {
    const { actions, container } = renderPane();
    const section = container.querySelector('[data-section="terminals"]') as HTMLElement;
    expect(within(section).getByRole("button", { name: /^ターミナル\s*2$/ })).toBeTruthy();
    expect(within(section).getByText("zsh")).toBeTruthy();
    expect(within(section).getByText("bash")).toBeTruthy();
    expect(within(section).queryByText("fish")).toBeNull();
    expect(within(section).queryByText("nu")).toBeNull();

    fireEvent.click(within(section).getByRole("button", { name: "新規ターミナル" }));
    await waitFor(() => expect(actions.openPanel).toHaveBeenCalledWith("ws1", { kind: "pty", ptyId: "pty-new" }));
    expect(actions.createTerminal).toHaveBeenCalledWith({ workspace_id: "ws1", session_id: "parent", cols: 80, rows: 24 });
  });

  it("接続先 PC のセッションはワークツリーの差分・削除を残し、ローカル専用のターミナル操作を出さない", async () => {
    vi.spyOn(window, "confirm").mockReturnValue(true);
    const { actions, container } = renderPane({ peerName: "Desk PC", terminals: [] });
    const terminals = container.querySelector('[data-section="terminals"]') as HTMLElement;
    expect(within(terminals).getByText("接続先 PC「Desk PC」のセッションです。ターミナルはこの画面から起動できません。")).toBeTruthy();
    expect(within(terminals).queryByRole("button", { name: "新規ターミナル" })).toBeNull();

    fireEvent.contextMenu(screen.getByText("feature/issue-1"));
    expect(screen.queryByRole("menuitem", { name: "このワークツリーで新規ターミナル" })).toBeNull();
    fireEvent.click(screen.getByRole("menuitem", { name: "差分を開く" }));
    expect(actions.openPanel).toHaveBeenCalledWith("ws1", { kind: "diff", workspaceId: "ws1", worktreePath: "/wt/feature-1" });
    fireEvent.contextMenu(screen.getByText("feature/issue-1"));
    fireEvent.click(screen.getByRole("menuitem", { name: "feature-1 を削除" }));
    await waitFor(() => expect(actions.removeWorktree).toHaveBeenCalledWith("ws1", "/wt/feature-1"));
    expect(actions.createTerminal).not.toHaveBeenCalled();
  });

  it("セッション未選択ではセッション選択の案内だけを表示する", () => {
    const { container } = renderPane({ activeSessionId: null });
    const zone = container.querySelector('[data-scope="session"]') as HTMLElement;
    expect(within(zone).getByText("セッションを選択すると、このセッション専用の項目を表示します。")).toBeTruthy();
    expect(zone.querySelector(".nx-ri-scope-name")).toBeNull();
    expect(scopeSections(container, "session")).toEqual([]);
  });

  it("ワークスペースなし（scratch）のセッションはワークツリーに案内を表示し、作成ボタンを出さない", () => {
    const { container } = renderPane({ workspace: { ...workspace, is_scratch: true } });
    const section = container.querySelector('[data-section="worktrees"]') as HTMLElement;
    expect(
      within(section).getByText("ワークスペースなしのセッションでは、ワークスペース依存の項目は表示されません。"),
    ).toBeTruthy();
    expect(within(section).queryByRole("button", { name: "Worktree を追加" })).toBeNull();
    expect(within(section).queryByText("develop")).toBeNull();
  });

  it("サブエージェント/タスクはアクティブセッションの子孫とその関連ワークフローだけを表示する", () => {
    const { container } = renderPane();
    const section = container.querySelector('[data-section="subagents"]') as HTMLElement;
    const rowIds = Array.from(section.querySelectorAll("[data-agent-row]")).map((el) => el.getAttribute("data-agent-row"));
    expect(rowIds).toEqual(
      expect.arrayContaining(["session:child-run", "stage:run-1:build", "session:child-old", "session:grandchild", "workflow:run-2"]),
    );
    expect(rowIds).toHaveLength(5);
    expect(rowIds).not.toContain("session:parent");
    expect(rowIds).not.toContain("session:other-child");
    expect(rowIds).not.toContain("stage:run-other:x");
  });

  it("sessionFamilyIds は再帰的に子孫をたどり、循環でも停止する", () => {
    const sessions = [
      session({ session_id: "a" }),
      session({ session_id: "b", parent_session_id: "a" }),
      session({ session_id: "c", parent_session_id: "b" }),
      session({ session_id: "x", parent_session_id: "y" }),
      session({ session_id: "y", parent_session_id: "x" }),
    ];
    expect([...sessionFamilyIds(sessions, "a")].sort()).toEqual(["a", "b", "c"]);
    expect([...sessionFamilyIds(sessions, "b")].sort()).toEqual(["b", "c"]);
    expect([...sessionFamilyIds(sessions, "x")].sort()).toEqual(["x", "y"]);
  });

  it("ターミナルの右クリックで停止・生存中の強制削除・終了済みの即時削除を行う", async () => {
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    const { actions } = renderPane();

    fireEvent.contextMenu(screen.getByText("zsh"));
    fireEvent.click(screen.getByRole("menuitem", { name: "zsh を終了" }));
    await waitFor(() => expect(actions.killTerminal).toHaveBeenCalledWith("pty-a"));

    fireEvent.contextMenu(screen.getByText("zsh"));
    fireEvent.click(screen.getByRole("menuitem", { name: "zsh を削除" }));
    await waitFor(() => expect(actions.deleteTerminal).toHaveBeenCalledWith("pty-a", true));
    expect(confirm).toHaveBeenCalledTimes(1);

    fireEvent.contextMenu(screen.getByText("bash"));
    expect((screen.getByRole("menuitem", { name: "bash を終了" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("menuitem", { name: "bash を削除" }));
    await waitFor(() => expect(actions.deleteTerminal).toHaveBeenCalledWith("pty-b", false));
    expect(confirm).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByText("bash"));
    expect(actions.openPanel).toHaveBeenCalledWith("ws1", { kind: "pty", ptyId: "pty-b" });
  });

  it("稼働中サブエージェントとステージを ModelIcon・1 秒刻みの稼働時間付きで表示し、停止できる", async () => {
    vi.useFakeTimers({ now: NOW, toFake: ["Date", "setInterval", "clearInterval"] });
    const { actions, container } = renderPane();

    const child = container.querySelector('[data-agent-row="session:child-run"]') as HTMLElement;
    expect(within(child).getByText("29秒")).toBeTruthy();
    expect(child.querySelector('[data-model-brand="openai"]')).not.toBeNull();
    expect(within(child).getByText("GPT-5 · High")).toBeTruthy();
    const stage = container.querySelector('[data-agent-row="stage:run-1:build"]') as HTMLElement;
    expect(within(stage).getByText("02:14")).toBeTruthy();
    expect(stage.querySelector('[data-model-brand="anthropic"]')).not.toBeNull();
    expect(within(stage).getByText("Claude Code CLI")).toBeTruthy();

    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(within(child).getByText("30秒")).toBeTruthy();
    expect(within(stage).getByText("02:15")).toBeTruthy();

    fireEvent.click(within(child).getByText("子エージェント"));
    expect(actions.openPanel).toHaveBeenCalledWith("ws1", { kind: "session", sessionId: "child-run" });

    fireEvent.click(within(child).getByRole("button", { name: "子エージェント の操作" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "実行停止" }));
    expect(actions.stopSession).toHaveBeenCalledWith("child-run");
    await act(async () => {});

    fireEvent.contextMenu(stage);
    fireEvent.click(screen.getByRole("menuitem", { name: "実行停止" }));
    expect(actions.cancelWorkflow).toHaveBeenCalledWith("run-1");

    const past = screen.getByRole("button", { name: /以前のエージェント \/ 完了タスク \(3\)/ });
    const pastBody = sectionBody(container, "pastAgents");
    const pastChevron = past.querySelector(".nx-collapsible-chevron") as HTMLElement;
    expect(past.getAttribute("aria-expanded")).toBe("false");
    expect(pastBody.getAttribute("data-open")).toBe("false");
    expect(pastBody.getAttribute("aria-hidden")).toBe("true");
    expect(pastChevron.getAttribute("data-open")).toBe("false");
    fireEvent.click(past);
    expect(past.getAttribute("aria-expanded")).toBe("true");
    expect(pastBody.getAttribute("data-open")).toBe("true");
    expect(pastChevron.getAttribute("data-open")).toBe("true");
    expect(within(pastBody).getByText("古い子")).toBeTruthy();
    expect(within(pastBody).getByText("完了済み WF")).toBeTruthy();
    expect(container.querySelector('[data-agent-row="session:parent"]')).toBeNull();
  });

  it("非稼働の子セッションに紐づく waiting_gate ステージを重複排除で消さない", () => {
    const { container } = renderPane({
      sessions: [
        session({ session_id: "parent", title: "親セッション" }),
        session({
          session_id: "child-old",
          parent_session_id: "parent",
          status: "stopped",
          model_override: "claude-opus-4-6",
          reasoning_effort: "high",
        }),
      ],
      workflowRuns: [
        run({
          workflow_run_id: "run-g",
          status: "waiting_gate",
          stages: [
            {
              stage_id: "gate",
              display_name: "承認",
              stage_kind: "agent",
              driver_id: "claude-code",
              status: "waiting_gate",
              depends_on: [],
              session_id: "child-old",
              started_at_ms: NOW - 5_000,
              updated_at_ms: NOW,
            },
          ],
        }),
      ],
    });
    const stage = container.querySelector('[data-agent-row="stage:run-g:gate"]') as HTMLElement;
    expect(stage).not.toBeNull();
    expect(within(stage).getByText("承認待ち")).toBeTruthy();
    expect(within(stage).getByText("Claude Opus 4.6 · High")).toBeTruthy();
  });

  it("稼働 0 件・折りたたみ中はタイマーを起動せず、アンマウント時に clearInterval する", () => {
    const setIntervalSpy = vi.spyOn(window, "setInterval");
    const clearIntervalSpy = vi.spyOn(window, "clearInterval");
    const props = { workspaceId: "ws1", activeSessionId: "p", workflowRuns: [], actions: makeActions() };
    const idle = render(<SubagentsTasksSection {...props} sessions={[session({ parent_session_id: "p", status: "stopped" })]} />);
    expect(setIntervalSpy).not.toHaveBeenCalled();
    idle.unmount();

    const running = [session({ session_id: "c", parent_session_id: "p", status: "running" })];
    setSectionCollapsed("subagents", true);
    const collapsed = render(<SubagentsTasksSection {...props} sessions={running} />);
    expect(setIntervalSpy).not.toHaveBeenCalled();
    collapsed.unmount();

    setSectionCollapsed("subagents", false);
    const live = render(<SubagentsTasksSection {...props} sessions={running} />);
    expect(setIntervalSpy).toHaveBeenCalledTimes(1);
    const timer = setIntervalSpy.mock.results[0]!.value;
    live.unmount();
    expect(clearIntervalSpy).toHaveBeenCalledWith(timer);
  });

  it("update_steps の最新スナップショットをタスク進捗として表示し、タイマーは起動しない", () => {
    const setIntervalSpy = vi.spyOn(window, "setInterval");
    const { container } = renderTimeline([
      requested("c1", "update_steps", { steps: [{ title: "古い手順", status: "in_progress" }] }),
      completed("c1"),
      requested("c2", "update_steps", {
        steps: [
          { title: "調査", status: "done" },
          { title: "実装", status: "in_progress" },
          { title: "検証", status: "pending" },
          { title: "公開", status: "failed" },
        ],
      }),
      completed("c2"),
    ]);
    expect(screen.getByText("タスク進捗 (1/4)")).toBeTruthy();
    expect(screen.queryByText("古い手順")).toBeNull();
    const past = sectionBody(container, "pastAgents");
    expect(taskStatusOf("実装")).toBe("in_progress");
    expect(taskStatusOf("検証")).toBe("pending");
    expect(past.contains(screen.getByText("実装"))).toBe(false);
    expect(within(past).getByText("調査")).toBeTruthy();
    expect(within(past).getByText("公開")).toBeTruthy();
    expect(pillOf(container)).toBe("1");
    expect(setIntervalSpy).not.toHaveBeenCalled();
  });

  describe("dynamic_agents のワーカー", () => {
    const extract = (events: TimedEvent[]) =>
      extractTimelineSubagentsAndTasks(timelineOf(events), runningParent, new Set(["p"]));
    const start = (id: string, state = "starting") => [
      requested(id, "dynamic_agents/start_worker", { owner: id }, NOW - 5000),
      completed(id, NOW - 4000, JSON.stringify({ job_id: id, state })),
    ];

    it("各ドライバーの起動を表示し、経路選択と他サーバーを除外する", () => {
      const args = { owner: "監査" };
      const wrapper = { ServerName: "dynamic_agents", ToolName: "focused_audit", Arguments: args };
      const { container } = renderTimeline([
        requested("a", "mcp_dynamic_agents_start_worker", { decision_id: "設計" }),
        completed("a", NOW, '{"state":"starting"}'),
        requested("b", "call_mcp_tool", wrapper),
        completed("b"),
        requested("c", "call_mcp_tool", { ...wrapper, Arguments: JSON.stringify(args), toolSummary: "検証" }),
        completed("c"),
        requested("d", "mcp__dynamic_agents__focused_audit", {}),
        completed("d"),
        requested("e", "mcp:dynamic_agents:start_worker", { toolSummary: "調査" }),
        completed("e"),
        ...start("実装", "running"),
        requested("f", "dynamic_agents/route_task", {}),
        requested("g", "call_mcp_tool", { ...wrapper, ServerName: "other" }),
      ]);
      expect(pillOf(container)).toBe("6");
      for (const title of ["設計", "監査", "検証", "focused_audit", "調査", "実装"]) {
        expect(screen.getByText(title)).toBeTruthy();
      }
    });

    it("切れた要約のジョブを待機、再開、完了まで追跡する", () => {
      const summary = JSON.stringify({
        job_id: "worker-1", state: "approval_pending", provider: "codex", model: "gpt-5", effort: "high", detail: "x".repeat(200),
      }).slice(0, 200);
      const events = [requested("a", "dynamic_agents/start_worker", {}), completed("a", NOW, summary)];
      expect(extract(events).active).toMatchObject([
        { status: "waiting_gate", driverId: "acp:codex", model: "gpt-5", effort: "high" },
      ]);
      const args = { job_id: "worker-1" };
      events.push(requested("b", "dynamic_agents/reply_worker_request", args), completed("b", NOW, '{"state":"running"}'));
      expect(extract(events).active[0].status).toBe("running");
      events.push(requested("c", "dynamic_agents/poll_worker", args), completed("c", NOW + 1000, '{"state":"completed"}'));
      expect(extract(events)).toMatchObject({ active: [], past: [{ status: "completed", finishedAtMs: NOW + 1000 }] });
    });

    it("複数ジョブの状態を個別に照合し、不完全な組を無視する", () => {
      const events = [
        ...start("a"), ...start("b"), ...start("c"),
        requested("list", "dynamic_agents/worker_status", {}),
      ];
      const summary = '{"jobs":[{"job_id":"b","state":"failed"},{"job_id":"a","state":"input_pending"},{"job_id":"c"},{"state":"completed"}]}';
      for (const raw of [summary, summary.slice(0, -2)]) {
        expect(extract([...events, completed("list", NOW, raw)])).toMatchObject({
          active: [{ title: "a", status: "waiting_gate" }, { title: "c", status: "running" }],
          past: [{ title: "b", status: "failed", finishedAtMs: NOW }],
        });
      }
    });

    it("途中で切れたジョブ ID や起動時の呼び出し ID から停止対象を推測しない", () => {
      const events = [
        requested("a", "dynamic_agents/start_worker", {}),
        completed("a", NOW, '{"job_id":"worker'),
        requested("stop", "dynamic_agents/stop_worker", { job_id: "a" }),
        completed("stop"),
        requested("poll", "dynamic_agents/poll_worker", { job_id: "worker" }),
        completed("poll", NOW, '{"state":"completed"}'),
      ];
      expect(extract(events)).toMatchObject({ active: [{ status: "running" }], past: [] });
    });

    it("同期完了後に同じジョブを重複なく再開し、停止成功時だけ終了する", () => {
      const args = { job_id: "a" };
      const events = [
        ...start("a", "completed"), ...start("b", "failed"),
        requested("again", "dynamic_agents/start_worker", { ...args, provider: "antigravity" }),
        completed("again"),
      ];
      expect(extract(events).past).toMatchObject([{ status: "completed", driverId: "acp:agy" }, { status: "failed" }]);
      events.push(requested("resume", "dynamic_agents/continue_worker", args), completed("resume"));
      events.push(requested("stop", "dynamic_agents/stop_worker", args));
      for (const result of [
        completed("stop", NOW, '{"isError":true}'),
        { kind: "tool_call_completed", turn_id: "t1", call_id: "stop", is_error: true, at: NOW } as TimedEvent,
      ]) {
        const { active, past } = extract([...events, result]);
        expect(active).toMatchObject([{ status: "running", finishedAtMs: undefined }]);
        expect(past).toHaveLength(1);
      }
      expect(extract([...events, completed("stop")])).toMatchObject({
        active: [], past: [{ status: "cancelled", finishedAtMs: NOW }, { status: "failed" }],
      });
    });
  });

  it("TodoWrite と同期 Agent・非同期 invoke_subagent を表示し、稼働中は経過時間つき、完了分は折りたたみに入れる", () => {
    vi.useFakeTimers({ now: NOW, toFake: ["Date", "setInterval", "clearInterval"] });
    const { container } = renderTimeline([
      requested("todo", "TodoWrite", {
        todos: [
          { content: "設計", status: "completed" },
          { content: "テスト", status: "pending" },
        ],
      }),
      completed("todo"),
      requested("done", "Agent", { description: "調査担当", model: "inherit" }, NOW - 60_000),
      completed("done", NOW - 50_000),
      requested("live", "invoke_subagent", { TypeName: "reviewer", Model: "gpt-5" }, NOW - 29_000),
      completed("live", NOW - 28_000, '{"conversationId":"conv-reviewer-01"}'),
    ]);
    expect(screen.getByText("タスク進捗 (1/2)")).toBeTruthy();
    const past = sectionBody(container, "pastAgents");
    const live = container.querySelector('[data-agent-row="tool:t1:live"]') as HTMLElement;
    expect(past.contains(live)).toBe(false);
    expect(within(live).getByText("reviewer")).toBeTruthy();
    expect(within(live).getByText("GPT-5")).toBeTruthy();
    expect(within(live).getByText("29秒")).toBeTruthy();
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(within(live).getByText("30秒")).toBeTruthy();
    const done = within(past).getByText("調査担当").closest("[data-agent-row]") as HTMLElement;
    expect(within(done).getByText("10秒")).toBeTruthy();
    expect(within(done).queryByText("inherit")).toBeNull();
  });

  it("pastAgents は初期・再起動・セッション切替時に常に折りたたまれ、同一セッション内の開閉だけ保持する", () => {
    localStorage.setItem(RIGHT_PANE_PREFS_KEY, JSON.stringify({ collapsed: { pastAgents: false } }));
    resetRightPanePrefsForTests();
    const { container, props, rerender } = renderPane();
    const getPastButton = () =>
      container.querySelector('[data-section="pastAgents"] > .nx-ri-section-header .nx-ri-section-toggle') as HTMLElement;
    expect(getPastButton().getAttribute("aria-expanded")).toBe("false");

    // 同一セッション内で手動展開・再折りたたみ（localStorage には永続化されない）
    localStorage.clear();
    fireEvent.click(getPastButton());
    expect(getPastButton().getAttribute("aria-expanded")).toBe("true");
    expect(localStorage.getItem(RIGHT_PANE_PREFS_KEY)).toBeNull();

    // 別セッションへ切り替えると即座に折りたたまれる
    rerender(<RightInspectorPane {...props} activeSessionId="other-root" />);
    expect(getPastButton().getAttribute("aria-expanded")).toBe("false");

    // 元のセッションに戻っても折りたたまれたまま
    rerender(<RightInspectorPane {...props} activeSessionId="parent" />);
    expect(getPastButton().getAttribute("aria-expanded")).toBe("false");
  });

  it("後続ターン開始・セッション停止・全件完了後のターン終了で過去タスクを pastAgents へ整理する", () => {
    const t1WithOpenTask = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, event: { kind: "turn_started", turn_id: "t1" }, timestampMs: NOW - 60_000 },
      { seqId: 2, event: requested("u1", "update_steps", { steps: [{ title: "旧作業", status: "in_progress" }] }), timestampMs: NOW - 55_000 },
      { seqId: 3, event: completed("u1"), timestampMs: NOW - 54_000 },
      { seqId: 4, event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }, timestampMs: NOW - 50_000 },
      { seqId: 5, event: { kind: "turn_started", turn_id: "t2" }, timestampMs: NOW - 10_000 },
    ]);
    const { container, rerender, props } = renderPane({
      activeSessionId: "p",
      sessions: [runningParent],
      workflowRuns: [],
      activeTimeline: t1WithOpenTask,
    });
    const past = sectionBody(container, "pastAgents");
    expect(within(past).getByText("旧作業")).toBeTruthy();
    expect(screen.queryByText(/タスク進捗/)).toBeNull();
    expect(pillOf(container)).toBe("1");

    // セッション停止時も未完了タスクが pastAgents へ整理され activeCount に残留しない
    const singleTurnOpen = timelineOf([
      requested("u1", "update_steps", { steps: [{ title: "中断作業", status: "in_progress" }] }),
      completed("u1"),
    ]);
    const stoppedExtracted = extractTimelineSubagentsAndTasks(
      singleTurnOpen,
      { ...runningParent, status: "stopped" },
      new Set(["p"]),
    );
    expect(stoppedExtracted.openTasks).toEqual([]);
    expect(stoppedExtracted.closedTasks).toEqual([{ title: "中断作業", status: "in_progress" }]);
    expect(stoppedExtracted.tasksArchived).toBe(true);

    // ターン完了時に未完了タスクが 0 件なら tasksArchived = true になる
    const allDoneFinished = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, event: { kind: "turn_started", turn_id: "t1" }, timestampMs: NOW - 20_000 },
      { seqId: 2, event: requested("u1", "update_steps", { steps: [{ title: "完了作業", status: "done" }] }), timestampMs: NOW - 15_000 },
      { seqId: 3, event: completed("u1"), timestampMs: NOW - 14_000 },
      { seqId: 4, event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }, timestampMs: NOW - 10_000 },
    ]);
    rerender(
      <RightInspectorPane
        {...props}
        activeSessionId="p"
        sessions={[session({ session_id: "p", status: "idle" })]}
        workflowRuns={[]}
        activeTimeline={allDoneFinished}
      />,
    );
    expect(screen.queryByText(/タスク進捗/)).toBeNull();
    expect(within(sectionBody(container, "pastAgents")).getByText("完了作業")).toBeTruthy();
  });

  it("非同期バックグラウンド起動の各種ツールは status: ok 完了後も進行中ターンでは稼働中となり、同期起動は即完了/失敗になる", () => {
    const timeline = timelineOf([
      requested("sub1", "invoke_subagent", { Role: "設計担当" }, NOW - 50_000),
      completed("sub1", NOW - 49_000, '{"conversationId":"conv-design-01"}'),
      requested("sw1", "swarm", { action: "add", name: "builder" }, NOW - 45_000),
      completed("sw1", NOW - 44_000, "added"),
      requested("agBg", "Agent", { description: "非同期調査", run_in_background: true }, NOW - 40_000),
      completed("agBg", NOW - 39_000, "agentId: agent-bg-001"),
      requested("agMsg", "Task", { description: "通知型非同期" }, NOW - 35_000),
      completed("agMsg", NOW - 34_000, "Async agent launched (agentId: agent-bg-002)"),
      requested("agSync", "Agent", { description: "同期調査" }, NOW - 30_000),
      completed("agSync", NOW - 29_000, "done"),
      requested(
        "shBg1",
        "Bash",
        { command: "python3 invoke_agent.py --role worker --directory /repo", run_in_background: true },
        NOW - 25_000,
      ),
      completed("shBg1", NOW - 24_000, "backgroundTaskId: task-bg-100"),
      requested(
        "shBg2",
        "run_command",
        { CommandLine: "python invoke_agent.py --role reviewer --directory /repo", toolSummary: "レビュー" },
        NOW - 20_000,
      ),
      completed("shBg2", NOW - 19_000, "Command is running in background (task_id: task-bg-200)"),
      requested(
        "shFail",
        "run_command",
        { CommandLine: "python invoke_agent.py --role failed_worker --directory /repo" },
        NOW - 15_000,
      ),
      completed("shFail", NOW - 14_000, "Command exited with code 1"),
      requested(
        "shOk",
        "run_command",
        { CommandLine: "python invoke_agent.py --role ok_worker --directory /repo" },
        NOW - 10_000,
      ),
      completed("shOk", NOW - 9_000, "Command exited with code 0"),
    ]);
    const result = extractTimelineSubagentsAndTasks(timeline, runningParent, new Set(["p"]));
    expect(result.active.map((r) => r.title)).toEqual([
      "設計担当",
      "@builder",
      "非同期調査",
      "通知型非同期",
      "worker",
      "reviewer: レビュー",
    ]);
    expect(result.past.map((r) => [r.title, r.status])).toEqual([
      ["同期調査", "completed"],
      ["failed_worker", "failed"],
      ["ok_worker", "completed"],
    ]);

    const finished = applyAgentEventsBatch(timeline, [
      { seqId: 30, event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }, timestampMs: NOW },
    ]);
    const idle = { ...runningParent, status: "idle" } as const;
    const afterFinish = extractTimelineSubagentsAndTasks(finished, idle, new Set(["p"]));
    expect(afterFinish.active).toEqual(result.active);
    expect(afterFinish.past).toEqual(result.past);

    const next = applyAgentEventsBatch(finished, [
      { seqId: 31, event: { kind: "turn_started", turn_id: "t2" }, timestampMs: NOW + 1000 },
    ]);
    expect(extractTimelineSubagentsAndTasks(next, runningParent, new Set(["p"])).active).toEqual(result.active);

    const notified = applyAgentEventsBatch(next, [
      {
        seqId: 32,
        event: {
          kind: "text_delta",
          turn_id: "t2",
          delta: "<task-notification><task-id>agent-bg-001</task-id><status>completed</status></task-notification>",
        },
        timestampMs: NOW + 2000,
      },
    ]);
    const afterNotification = extractTimelineSubagentsAndTasks(notified, runningParent, new Set(["p"]));
    expect(afterNotification.active).toEqual(result.active.filter((row) => row.title !== "非同期調査"));
    expect(afterNotification.past).toContainEqual(
      expect.objectContaining({ title: "非同期調査", status: "completed", finishedAtMs: NOW + 2000 }),
    );
  });

  it("管理ツール・task-notification・完了報告メッセージで非同期サブエージェントを終了遷移させる", () => {
    const timeline = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, event: { kind: "turn_started", turn_id: "t1" }, timestampMs: NOW - 60_000 },
      { seqId: 2, event: requested("sub1", "invoke_subagent", { Role: "担当A" }, NOW - 58_000), timestampMs: NOW - 58_000 },
      { seqId: 3, event: completed("sub1", NOW - 57_000, '{"conversationId":"conv-kill-01"}'), timestampMs: NOW - 57_000 },
      { seqId: 4, event: requested("sub2", "invoke_subagent", { Role: "担当B" }, NOW - 56_000), timestampMs: NOW - 56_000 },
      { seqId: 5, event: completed("sub2", NOW - 55_000, '{"conversationId":"conv-killall-02"}'), timestampMs: NOW - 55_000 },
      { seqId: 6, event: requested("sw1", "swarm", { action: "add", name: "coder" }, NOW - 54_000), timestampMs: NOW - 54_000 },
      { seqId: 7, event: completed("sw1", NOW - 53_000, "added"), timestampMs: NOW - 53_000 },
      { seqId: 8, event: requested("sh1", "run_command", { CommandLine: "python invoke_agent.py --role bg1", IsDaemon: true }, NOW - 52_000), timestampMs: NOW - 52_000 },
      { seqId: 9, event: completed("sh1", NOW - 51_000, "TaskId: task-stop-01"), timestampMs: NOW - 51_000 },
      { seqId: 10, event: requested("ag1", "Agent", { description: "通知完了", run_in_background: true }, NOW - 50_000), timestampMs: NOW - 50_000 },
      { seqId: 11, event: completed("ag1", NOW - 49_000, "task_id: task-notify-01"), timestampMs: NOW - 49_000 },
      { seqId: 12, event: requested("ag2", "Agent", { description: "TaskStop停止", run_in_background: true }, NOW - 48_000), timestampMs: NOW - 48_000 },
      { seqId: 13, event: completed("ag2", NOW - 47_000, "task_id: task-ts-01"), timestampMs: NOW - 47_000 },
      { seqId: 14, event: requested("ag3", "Agent", { description: "メッセージ報告", run_in_background: true }, NOW - 46_000), timestampMs: NOW - 46_000 },
      { seqId: 15, event: completed("ag3", NOW - 45_000, "agentId: agent-msg-9999"), timestampMs: NOW - 45_000 },
      // 明示的停止・完了突合
      { seqId: 16, event: requested("k1", "manage_subagents", { Action: "kill", ConversationIds: ["conv-kill-01"] }, NOW - 40_000), timestampMs: NOW - 40_000 },
      { seqId: 17, event: completed("k1", NOW - 39_000, "killed"), timestampMs: NOW - 39_000 },
      { seqId: 18, event: requested("k2", "manage_subagents", { Action: "kill_all" }, NOW - 38_000), timestampMs: NOW - 38_000 },
      { seqId: 19, event: completed("k2", NOW - 37_000, "killed all"), timestampMs: NOW - 37_000 },
      { seqId: 20, event: requested("k3", "swarm", { action: "kill", name: "coder" }, NOW - 36_000), timestampMs: NOW - 36_000 },
      { seqId: 21, event: completed("k3", NOW - 35_000, "killed"), timestampMs: NOW - 35_000 },
      { seqId: 22, event: requested("k4", "manage_task", { Action: "kill", TaskId: "task-stop-01" }, NOW - 34_000), timestampMs: NOW - 34_000 },
      { seqId: 23, event: completed("k4", NOW - 33_000, "killed"), timestampMs: NOW - 33_000 },
      { seqId: 24, event: requested("k5", "TaskStop", { task_id: "task-ts-01" }, NOW - 32_000), timestampMs: NOW - 32_000 },
      { seqId: 25, event: completed("k5", NOW - 31_000, "stopped"), timestampMs: NOW - 31_000 },
      {
        seqId: 26,
        event: {
          kind: "text_delta",
          turn_id: "t1",
          delta: "<task-notification><task-id>task-notify-01</task-id><status>completed</status></task-notification>\nagent-msg-9999 failed with error",
        },
        timestampMs: NOW - 30_000,
      },
    ]);
    const result = extractTimelineSubagentsAndTasks(timeline, runningParent, new Set(["p"]));
    expect(result.active).toEqual([]);
    expect(result.past.map((r) => [r.title, r.status])).toEqual([
      ["担当A", "cancelled"],
      ["担当B", "cancelled"],
      ["@coder", "cancelled"],
      ["bg1", "cancelled"],
      ["通知完了", "completed"],
      ["TaskStop停止", "cancelled"],
      ["メッセージ報告", "failed"],
    ]);
  });

  it("実行中ターンへ途中送信されたユーザー発話の task-notification でも終了遷移させる", () => {
    const timeline = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, event: { kind: "turn_started", turn_id: "t1" }, timestampMs: NOW - 60_000 },
      { seqId: 2, event: requested("ag1", "Agent", { description: "通知完了", run_in_background: true }, NOW - 50_000), timestampMs: NOW - 50_000 },
      { seqId: 3, event: completed("ag1", NOW - 49_000, "task_id: task-notify-01"), timestampMs: NOW - 49_000 },
      {
        seqId: 4,
        event: {
          kind: "user_message",
          turn_id: "t1",
          content: "<task-notification><task-id>task-notify-01</task-id><status>completed</status></task-notification>",
        },
        timestampMs: NOW - 30_000,
      },
    ]);
    const result = extractTimelineSubagentsAndTasks(timeline, runningParent, new Set(["p"]));
    expect(result.active).toEqual([]);
    expect(result.past.map((r) => [r.title, r.status])).toEqual([["通知完了", "completed"]]);
  });

  it.each([
    ["completed", "cancelled"],
    ["cancelled", "cancelled"],
    ["error", "failed"],
  ] as const)("親ターンが %s の場合に追跡不能な子と claude-cli の中断を区別する", (reason, status) => {
    const timeline = timelineOf([
      requested("unknown", "invoke_subagent", { Role: "追跡不能" }),
      completed("unknown", NOW - 2000, "launched"),
      requested("known", "invoke_subagent", { Role: "追跡可能" }),
      completed("known", NOW - 1000, '{"conversationId":"conv-known-01"}'),
    ]);
    const finished = applyAgentEventsBatch(timeline, [
      { seqId: 10, event: { kind: "turn_finished", turn_id: "t1", stop_reason: reason }, timestampMs: NOW },
    ]);
    const idle = { ...runningParent, status: "idle", driver_id: "acp:codex" } as const;
    const result = extractTimelineSubagentsAndTasks(finished, idle, new Set(["p"]));
    expect(result.active).toMatchObject([{ title: "追跡可能", status: "running" }]);
    expect(result.past).toMatchObject([{ title: "追跡不能", status }]);

    const claude = extractTimelineSubagentsAndTasks(finished, { ...idle, driver_id: "claude-cli" }, new Set(["p"]));
    if (reason === "completed") {
      expect(claude.active).toMatchObject([{ title: "追跡可能", status: "running" }]);
      expect(claude.past).toMatchObject([{ title: "追跡不能", status }]);
    } else {
      expect(claude.active).toEqual([]);
      expect(claude.past).toMatchObject([{ title: "追跡不能", status }, { title: "追跡可能", status }]);
    }
  });

  it("インポート履歴・セッション停止/エラー・後続ターンの TaskOutput 完了で非同期の子を履歴に移す", () => {
    const runningLaunch = timelineOf([
      requested("sub1", "invoke_subagent", { Role: "残留候補" }, NOW - 30_000),
      completed("sub1", NOW - 29_000, '{"conversationId":"conv-leak-01"}'),
    ]);

    const finishedTurn = applyAgentEventsBatch(runningLaunch, [
      { seqId: 10, event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }, timestampMs: NOW - 10_000 },
    ]);
    const imported = extractTimelineSubagentsAndTasks(
      runningLaunch,
      { ...runningParent, driver_id: "import:claude-code" },
      new Set(["p"]),
    );
    expect(imported.active).toEqual([]);
    expect(imported.past.map((r) => [r.title, r.status])).toEqual([["残留候補", "completed"]]);

    const stopped = extractTimelineSubagentsAndTasks(finishedTurn, { ...runningParent, status: "stopped" }, new Set(["p"]));
    expect(stopped.active).toEqual([]);
    expect(stopped.past.map((r) => [r.title, r.status])).toEqual([["残留候補", "cancelled"]]);

    const errored = extractTimelineSubagentsAndTasks(finishedTurn, { ...runningParent, status: "error" }, new Set(["p"]));
    expect(errored.active).toEqual([]);
    expect(errored.past.map((r) => [r.title, r.status])).toEqual([["残留候補", "failed"]]);

    const waitingNextTurn = applyAgentEventsBatch(finishedTurn, [
      { seqId: 11, event: { kind: "turn_started", turn_id: "t2" }, timestampMs: NOW - 5_000 },
      {
        seqId: 12,
        event: {
          kind: "tool_call_requested",
          turn_id: "t2",
          call_id: "wait1",
          tool_name: "TaskOutput",
          arguments_json: JSON.stringify({ task_id: "conv-leak-01" }),
        },
        timestampMs: NOW - 4_000,
      },
    ]);
    const whileWaiting = extractTimelineSubagentsAndTasks(waitingNextTurn, runningParent, new Set(["p"]));
    expect(whileWaiting.active.map((r) => r.title)).toEqual(["残留候補"]);
    expect(whileWaiting.past).toEqual([]);

    // 待機していた TaskOutput が完了したら past へ移る
    const waitDone = applyAgentEventsBatch(waitingNextTurn, [
      {
        seqId: 13,
        event: {
          kind: "tool_call_completed",
          turn_id: "t2",
          call_id: "wait1",
          is_error: false,
          summary: "completed",
        },
        timestampMs: NOW - 2_000,
      },
    ]);
    const afterWaitDone = extractTimelineSubagentsAndTasks(waitDone, runningParent, new Set(["p"]));
    expect(afterWaitDone.active).toEqual([]);
    expect(afterWaitDone.past.map((r) => [r.title, r.status])).toEqual([["残留候補", "completed"]]);
  });

  it("シェル実行は外部担当の起動だけをサブエージェントとして抽出する", () => {
    const { active, past } = extractTimelineSubagentsAndTasks(
      timelineOf([
        requested("a", "run_command", { CommandLine: "python invoke_agent.py --role worker --directory .", toolSummary: "Issue 実装" }),
        requested("b", "run_command", { CommandLine: "cargo test --workspace" }),
        requested("c", "command_execution", { command: "python3 invoke_api_worker.py --provider openai" }),
        requested("d", "Bash", { command: "cat invoke_agent.py" }),
        requested("e", "Bash", { command: "pnpm test", description: "invoke_agent.py --role の確認" }),
      ]),
      runningParent,
      new Set(["p"]),
    );
    expect(active.map((row) => row.title)).toEqual(["worker: Issue 実装", "openai"]);
    expect(past).toEqual([]);
  });

  it("TaskCreate / TaskUpdate を結果の ID で畳み込み、update_plan は新しい全件で置き換える", () => {
    const events = [
      requested("c1", "TaskCreate", { subject: "削除対象" }),
      completed("c1", NOW, "Task #4 created successfully: 削除対象"),
      requested("c2", "TaskCreate", { subject: "実装" }),
      completed("c2", NOW, "Task #5 created successfully: 実装"),
      requested("u1", "TaskUpdate", { taskId: "4", status: "deleted" }),
      requested("u2", "TaskUpdate", { taskId: "5", status: "in_progress" }),
      requested("u3", "TaskUpdate", { taskId: "5", subject: "実装と検証" }),
    ];
    const tasksOf = (list: TimedEvent[]) =>
      extractTimelineSubagentsAndTasks(timelineOf(list), runningParent, new Set(["p"])).tasks;
    expect(tasksOf(events)).toEqual([{ title: "実装と検証", status: "in_progress" }]);
    expect(tasksOf([...events, requested("p1", "update_plan", { plan: [{ step: "計画", status: "completed" }] })])).toEqual([
      { title: "計画", status: "done" },
    ]);
  });

  it("swarm は add だけ、接続通知は未知の子だけを補い、停止済みセッションの実行中呼び出しは稼働中にしない", () => {
    const timeline = timelineOf([
      requested("s1", "swarm", { action: "add", name: "team", n: 3 }),
      requested("s2", "swarm", { action: "status", name: "team" }),
      requested("a1", "Agent", { description: "差分確認", subagent_type: "Explore" }),
      { kind: "subagent_linked", child_session_id: "known", role: "既知" },
      { kind: "subagent_linked", child_session_id: "unknown", role: "未知" },
      { kind: "subagent_linked", child_session_id: "unknown", role: "未知" },
    ]);
    const running = extractTimelineSubagentsAndTasks(timeline, runningParent, new Set(["p", "known"]));
    expect(running.active.map((row) => [row.title, row.timeline?.count, row.timeline?.detail])).toEqual([
      ["@team", 3, undefined],
      ["差分確認", undefined, "Explore"],
    ]);
    expect(running.past.map((row) => row.title)).toEqual(["未知"]);

    const stopped = extractTimelineSubagentsAndTasks(timeline, { ...runningParent, status: "stopped" }, new Set(["p", "known"]));
    expect(stopped.active).toEqual([]);
    expect(stopped.past.map((row) => row.status)).toEqual(["cancelled", "cancelled", ""]);

    const peer = extractTimelineSubagentsAndTasks(
      timeline,
      { ...runningParent, session_id: "peer::pc::p" },
      new Set(["peer::pc::p", "peer::pc::known", "peer::pc::unknown"]),
    );
    expect(peer.past).toEqual([]);
  });

  it("通常ツール大量呼び出し・非該当シェルツールでは JSON.parse を呼ばず、未完了追跡 0 件時はメッセージの改行分割も行わない", () => {
    const events: TimedEvent[] = [];
    for (let i = 0; i < 50; i++) {
      events.push(requested(`read-${i}`, "read_file", { Path: `/repo/file-${i}.ts` }));
      events.push(completed(`read-${i}`, NOW - 10_000, "file content"));
    }
    for (let i = 0; i < 20; i++) {
      events.push(requested(`edit-${i}`, "edit_file", { Path: `/repo/file-${i}.ts`, Target: "a", Replacement: "b" }));
      events.push(completed(`edit-${i}`, NOW - 9_000, "ok"));
    }
    for (let i = 0; i < 10; i++) {
      events.push(requested(`sh-${i}`, "run_command", { CommandLine: "cargo test --workspace" }));
      events.push(completed(`sh-${i}`, NOW - 8_000, "Command exited with code 0"));
    }
    events.push({ kind: "user_message", turn_id: "t1", content: "line1\nline2\n<task-notification><task-id>none</task-id></task-notification>" });
    events.push({ kind: "text_delta", turn_id: "t1", delta: "summary\nline2\nline3" });

    const timeline = timelineOf(events);
    const parseSpy = vi.spyOn(JSON, "parse");
    const splitSpy = vi.spyOn(String.prototype, "split");
    try {
      const result = extractTimelineSubagentsAndTasks(timeline, runningParent, new Set(["p"]));
      expect(result.active).toEqual([]);
      expect(result.past).toEqual([]);
      expect(result.tasks).toEqual([]);
      expect(parseSpy).not.toHaveBeenCalled();
      expect(splitSpy).not.toHaveBeenCalled();
    } finally {
      parseSpy.mockRestore();
      splitSpy.mockRestore();
    }
  });

  it("WeakMap による TurnView 単位メモ化により、ライブイベント追加時に完了済み過去ターンのツール引数を再パースしない", () => {
    const initial = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, event: { kind: "turn_started", turn_id: "t1" }, timestampMs: NOW - 30_000 },
      {
        seqId: 2,
        event: requested("u1", "update_steps", { steps: [{ title: "完了手順", status: "done" }] }),
        timestampMs: NOW - 29_000,
      },
      { seqId: 3, event: completed("u1", NOW - 28_000, "ok"), timestampMs: NOW - 28_000 },
      {
        seqId: 4,
        event: requested("sub1", "invoke_subagent", { Role: "過去担当" }, NOW - 27_000),
        timestampMs: NOW - 27_000,
      },
      {
        seqId: 5,
        event: completed("sub1", NOW - 26_000, '{"conversationId":"conv-memo-01"}'),
        timestampMs: NOW - 26_000,
      },
      { seqId: 6, event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }, timestampMs: NOW - 20_000 },
      { seqId: 7, event: { kind: "turn_started", turn_id: "t2" }, timestampMs: NOW - 10_000 },
      { seqId: 8, event: requested("read1", "read_file", { Path: "/repo/a.ts" }), timestampMs: NOW - 9_000 },
      { seqId: 9, event: completed("read1", NOW - 8_000, "content"), timestampMs: NOW - 8_000 },
    ]);

    const parseSpy = vi.spyOn(JSON, "parse");
    try {
      const first = extractTimelineSubagentsAndTasks(initial, runningParent, new Set(["p"]));
      expect(first.tasks).toEqual([{ title: "完了手順", status: "done" }]);
      expect(first.active).toMatchObject([{ title: "過去担当", status: "running" }]);
      // 初回は t1 の update_steps と invoke_subagent のみパースされる（read_file はスキップ）
      expect(parseSpy.mock.calls.length).toBeGreaterThan(0);

      parseSpy.mockClear();
      const withLiveDelta = applyAgentEventsBatch(initial, [
        { seqId: 10, event: { kind: "text_delta", turn_id: "t2", delta: "進捗報告\n2行目" }, timestampMs: NOW - 5_000 },
      ]);
      expect(withLiveDelta.turns.t1).toBe(initial.turns.t1);

      const second = extractTimelineSubagentsAndTasks(withLiveDelta, runningParent, new Set(["p"]));
      expect(second.tasks).toEqual([{ title: "完了手順", status: "done" }]);
      expect(second.active).toEqual(first.active);
      expect(parseSpy).not.toHaveBeenCalled();
    } finally {
      parseSpy.mockRestore();
    }
  });

  it("formatElapsed は秒・分・時間で表記を切り替える", () => {
    expect(formatElapsed(29_400)).toBe("29秒");
    expect(formatElapsed(134_000)).toBe("02:14");
    expect(formatElapsed(3_723_000)).toBe("1:02:03");
    expect(formatElapsed(-5)).toBe("0秒");
  });

  it("同一ワークスペース内でセッションを切り替えるとターミナル・サブエージェントのエラーと行メニューをクリアする", async () => {
    const { actions, container, props, rerender } = renderPane();
    actions.createTerminal.mockRejectedValueOnce(new Error("pty failed"));
    actions.stopSession.mockRejectedValueOnce(new Error("stop failed"));

    const terminals = container.querySelector('[data-section="terminals"]') as HTMLElement;
    fireEvent.click(within(terminals).getByRole("button", { name: "新規ターミナル" }));
    await waitFor(() => expect(within(terminals).getByRole("alert")).toBeTruthy());

    const subagents = container.querySelector('[data-section="subagents"]') as HTMLElement;
    const child = container.querySelector('[data-agent-row="session:child-run"]') as HTMLElement;
    fireEvent.click(within(child).getByRole("button", { name: "子エージェント の操作" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "実行停止" }));
    await waitFor(() => expect(within(subagents).getByRole("alert")).toBeTruthy());

    // ワークツリー行メニューを開いた状態で別セッションへ切り替える。
    fireEvent.contextMenu(screen.getByText("feature/issue-1"));
    expect(screen.getByRole("menu")).toBeTruthy();

    rerender(<RightInspectorPane {...props} activeSessionId="other-root" />);
    await waitFor(() => {
      expect(within(terminals).queryByRole("alert")).toBeNull();
      expect(within(subagents).queryByRole("alert")).toBeNull();
      expect(screen.queryByRole("menu")).toBeNull();
    });
  });
});

describe("GithubInspectorTab", () => {
  it("マイルストーン進捗と Issue を表示し、状態・ラベルで絞り込み、https 以外のリンクを無効化する", async () => {
    const { rpc, actions, container } = renderGithub();

    await screen.findByText("右ペインを追加");
    expect(rpc).toHaveBeenCalledWith("github.summary", { workspace_id: "ws1", state_filter: "open", force_refresh: false });
    const progress = screen.getByRole("progressbar", { name: "v1.5" });
    expect(progress.getAttribute("aria-valuenow")).toBe("75");
    expect(screen.getByText("3 / 4 · 75%")).toBeTruthy();

    expect(screen.getByRole("link", { name: /右ペインを追加/ }).getAttribute("href")).toBe("https://github.com/owner/repo/issues/12");
    expect(within(container.querySelector('[data-issue="13"]') as HTMLElement).queryByRole("link")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Closed" }));
    await waitFor(() =>
      expect(rpc).toHaveBeenLastCalledWith("github.summary", { workspace_id: "ws1", state_filter: "closed", force_refresh: false }),
    );
    fireEvent.change(screen.getByRole("combobox", { name: "すべてのラベル" }), { target: { value: "type: bug" } });
    await waitFor(() =>
      expect(rpc).toHaveBeenLastCalledWith("github.summary", {
        workspace_id: "ws1",
        state_filter: "closed",
        label: "type: bug",
        force_refresh: false,
      }),
    );
    fireEvent.change(screen.getByRole("combobox", { name: "すべてのマイルストーン" }), { target: { value: "v1.5" } });
    await waitFor(() =>
      expect(rpc).toHaveBeenLastCalledWith("github.summary", expect.objectContaining({ milestone: "v1.5" })),
    );

    fireEvent.click(within(container.querySelector('[data-issue="12"]') as HTMLElement).getByRole("button"));
    expect(actions.requestNewSession).toHaveBeenCalledWith({ workspaceId: "ws1", title: "#12 右ペインを追加" });

    fireEvent.click(screen.getByRole("button", { name: "再読み込み" }));
    await waitFor(() =>
      expect(rpc).toHaveBeenLastCalledWith("github.summary", expect.objectContaining({ force_refresh: true })),
    );
  });

  it("gh 未認証や RPC 失敗でもクラッシュせず案内カードと再読み込みを表示する", async () => {
    const rpc = vi
      .fn()
      .mockResolvedValueOnce({ ...githubReady(), status: "gh_unauthenticated", issues: [], milestones: [] })
      .mockRejectedValueOnce(new Error("daemon offline"))
      .mockResolvedValue(githubReady());
    renderGithub(rpc);

    const card = await screen.findByRole("status");
    expect(card.getAttribute("data-status")).toBe("gh_unauthenticated");
    expect(within(card).getByText("gh auth login で GitHub に認証してください。")).toBeTruthy();

    fireEvent.click(within(card).getByRole("button", { name: "再読み込み" }));
    expect(await screen.findByText("daemon offline")).toBeTruthy();
    expect(screen.getByRole("status").getAttribute("data-status")).toBe("rpc_error");

    fireEvent.click(screen.getByRole("button", { name: "再読み込み" }));
    expect(await screen.findByText("右ペインを追加")).toBeTruthy();
    expect(rpc).toHaveBeenLastCalledWith("github.summary", expect.objectContaining({ force_refresh: true }));
  });

  it("onOpenUrl 指定時は修飾キーなしの左クリックだけを委譲し、未指定時は外部リンクのまま開く", async () => {
    const prevented: boolean[] = [];
    const record = (event: Event) => {
      prevented.push(event.defaultPrevented);
      event.preventDefault();
    };
    window.addEventListener("click", record);
    try {
      const onOpenUrl = vi.fn();
      const view = renderGithub(undefined, onOpenUrl);
      const link = await screen.findByRole("link", { name: /右ペインを追加/ });
      expect(link.getAttribute("target")).toBe("_blank");
      fireEvent.click(link);
      expect(onOpenUrl).toHaveBeenCalledWith("https://github.com/owner/repo/issues/12");
      fireEvent.click(link, { ctrlKey: true });
      expect(onOpenUrl).toHaveBeenCalledTimes(1);
      view.unmount();

      renderGithub();
      fireEvent.click(await screen.findByRole("link", { name: /右ペインを追加/ }));
      expect(prevented).toEqual([true, false, false]);
    } finally {
      window.removeEventListener("click", record);
    }
  });

  it("safeExternalUrl は認証情報・制御文字を含まない https のみを正規化して許可する", () => {
    expect(safeExternalUrl("https://github.com/a/b")).toBe("https://github.com/a/b");
    expect(safeExternalUrl("https://GitHub.com/a/../b")).toBe("https://github.com/b");
    expect(safeExternalUrl("http://github.com/a/b")).toBeNull();
    expect(safeExternalUrl("javascript:alert(1)")).toBeNull();
    expect(safeExternalUrl("data:text/html,<script>alert(1)</script>")).toBeNull();
    for (const control of ["\u0000", "\t", "\r\n", "\u001f", "\u007f"]) {
      expect(safeExternalUrl(`https://github.com/a${control}b`)).toBeNull();
      expect(safeExternalUrl(`java${control}script:alert(1)`)).toBeNull();
    }
    expect(safeExternalUrl(" https://github.com/a/b")).toBeNull();
    expect(safeExternalUrl("https://github.com/a/b ")).toBeNull();
    expect(safeExternalUrl("https://user:pass@github.com/a/b")).toBeNull();
    expect(safeExternalUrl("https://user@github.com/a/b")).toBeNull();
    expect(safeExternalUrl("not a url")).toBeNull();
    expect(safeExternalUrl(undefined)).toBeNull();
  });

  it("逆順に返った古い RPC 応答で新しい表示を上書きしない", async () => {
    const first = deferred<GithubSummaryResult>();
    const second = deferred<GithubSummaryResult>();
    const rpc = vi.fn().mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    const props = { rpc: rpc as unknown as RpcCaller, actions: makeActions() };
    const view = render(<GithubInspectorTab workspace={workspace} {...props} />);
    view.rerender(<GithubInspectorTab workspace={{ ...workspace, workspace_id: "ws2" }} {...props} />);
    expect(rpc).toHaveBeenLastCalledWith("github.summary", expect.objectContaining({ workspace_id: "ws2" }));

    await act(async () => second.resolve(issueOnly("新しい WS")));
    await act(async () => first.resolve(issueOnly("古い WS")));
    expect(screen.getByText("新しい WS")).toBeTruthy();
    expect(screen.queryByText("古い WS")).toBeNull();
  });

  it("ワークスペース解除後に届いた応答を反映しない", async () => {
    const pending = deferred<GithubSummaryResult>();
    const refetch = deferred<GithubSummaryResult>();
    const rpc = vi.fn().mockReturnValueOnce(pending.promise).mockReturnValueOnce(refetch.promise);
    const props = { rpc: rpc as unknown as RpcCaller, actions: makeActions() };
    const view = render(<GithubInspectorTab workspace={workspace} {...props} />);
    view.rerender(<GithubInspectorTab workspace={null} {...props} />);
    await act(async () => pending.resolve(issueOnly("解除前の応答")));
    expect(screen.getByText("ワークスペースを選択してください。")).toBeTruthy();

    view.rerender(<GithubInspectorTab workspace={workspace} {...props} />);
    expect(screen.queryByText("解除前の応答")).toBeNull();
    await act(async () => refetch.resolve(issueOnly("再取得")));
    expect(screen.getByText("再取得")).toBeTruthy();
  });
});

describe("UsageQuotaTab", () => {
  it("スコープ・期間を切り替えてトークンとコストを表示し、予算リングゲージと ModelIcon を描画する", async () => {
    const { rpc, container } = renderUsage();

    await waitFor(() => expect(container.querySelector('[data-scope="session"]')).not.toBeNull());
    const call = rpc.mock.calls[0] as unknown as [string, Record<string, unknown>];
    expect(call[0]).toBe("usage.summary");
    expect(call[1]).toMatchObject({ workspace_id: "ws1", session_id: "s-active" });
    expect(typeof call[1].today_start_ms).toBe("number");
    expect(screen.getAllByText("777").length).toBeGreaterThan(0);

    fireEvent.click(screen.getByRole("button", { name: "現在の WS" }));
    const metrics = () => container.querySelector(".nx-ri-metrics") as HTMLElement;
    expect(within(metrics()).getByText("10")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "累計" }));
    expect(within(metrics()).getByText("3,000")).toBeTruthy();
    expect(within(metrics()).getByText("単価未設定トークン")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "全体" }));
    expect(within(metrics()).getByText("30,000")).toBeTruthy();
    expect(within(metrics()).getByText("$1.50")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "今月" }));
    expect(within(metrics()).getByText("2,000")).toBeTruthy();

    const gauges = container.querySelectorAll('.nx-usage-gauges [role="progressbar"]');
    expect(Array.from(gauges).map((g) => [g.getAttribute("aria-label"), g.getAttribute("data-level")])).toEqual([
      ["ターン数", "warn"],
      ["入力トークン", "ok"],
      ["推定コスト", "over"],
    ]);
    const cost = screen.getByRole("progressbar", { name: "推定コスト" });
    expect(cost.getAttribute("aria-valuenow")).toBe("125");
    expect(within(cost).getByText("$2.50 / $2.00 · 残り $0.00")).toBeTruthy();

    const row = container.querySelector('[data-usage-session="s-active"]') as HTMLElement;
    expect(row.querySelector('[data-model-brand="openai"]')).not.toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /課金・利用枠メモ/ }));
    expect(screen.getByText(/公式テレメトリの利用率 % を表示/)).toBeTruthy();
    expect(screen.getByText(/単価未設定のため USD 換算していません/)).toBeTruthy();
  });

  it("セッション未選択時はセッションスコープを無効化してワークスペース集計を表示する", async () => {
    const { container } = renderUsage({ activeSessionId: null });
    await waitFor(() => expect(container.querySelector('[data-scope="workspace"]')).not.toBeNull());
    expect((screen.getByRole("button", { name: "現在のセッション" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("セッション切替時に古い集計を消し、逆順に返った古い応答を反映しない", async () => {
    const first = deferred<UsageSummaryResult>();
    const second = deferred<UsageSummaryResult>();
    const rpc = vi.fn().mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    const view = render(<UsageQuotaTab workspace={workspace} activeSessionId="s1" rpc={rpc as unknown as RpcCaller} />);
    await act(async () => first.resolve(usageWithSession(111)));
    expect(screen.getAllByText("111").length).toBeGreaterThan(0);

    const third = deferred<UsageSummaryResult>();
    rpc.mockReset().mockReturnValueOnce(third.promise).mockReturnValueOnce(second.promise);
    view.rerender(<UsageQuotaTab workspace={workspace} activeSessionId="s2" rpc={rpc as unknown as RpcCaller} />);
    expect(screen.queryByText("111")).toBeNull();
    view.rerender(<UsageQuotaTab workspace={workspace} activeSessionId="s3" rpc={rpc as unknown as RpcCaller} />);
    expect(rpc).toHaveBeenLastCalledWith("usage.summary", expect.objectContaining({ session_id: "s3" }));

    await act(async () => second.resolve(usageWithSession(333)));
    await act(async () => third.resolve(usageWithSession(222)));
    expect(screen.getAllByText("333").length).toBeGreaterThan(0);
    expect(screen.queryByText("222")).toBeNull();
  });

  it("ワークスペース切替時（同一 activeSessionId や null 遷移を含む）に旧ワークスペースの集計を即座にクリアする", async () => {
    const ws2: WorkspaceRecord = { ...workspace, workspace_id: "ws2", name: "repo2", root_path: "/repo2" };
    const ws1Res = deferred<UsageSummaryResult>();
    const ws2Res = deferred<UsageSummaryResult>();
    const nullRes = deferred<UsageSummaryResult>();
    const rpc = vi
      .fn()
      .mockReturnValueOnce(ws1Res.promise)
      .mockReturnValueOnce(ws2Res.promise)
      .mockReturnValueOnce(nullRes.promise);

    const view = render(<UsageQuotaTab workspace={workspace} activeSessionId="s1" rpc={rpc as unknown as RpcCaller} />);
    await act(async () => ws1Res.resolve(usageWithSession(444)));
    expect(screen.getAllByText("444").length).toBeGreaterThan(0);

    // 同一 activeSessionId のまま別ワークスペースへ切替 → 旧値が残らないこと
    view.rerender(<UsageQuotaTab workspace={ws2} activeSessionId="s1" rpc={rpc as unknown as RpcCaller} />);
    expect(screen.queryByText("444")).toBeNull();

    await act(async () => ws2Res.resolve(usageWithSession(555)));
    expect(screen.getAllByText("555").length).toBeGreaterThan(0);

    // workspace が null になったときも旧値を即座にクリアする
    view.rerender(<UsageQuotaTab workspace={null} activeSessionId="s1" rpc={rpc as unknown as RpcCaller} />);
    expect(screen.queryByText("555")).toBeNull();
  });

  it("quota_windows に公式 % 枠と観測トークン枠を誠実に描画し、編集 UI や偽の % を出さない", async () => {
    const withWindows: UsageSummaryResult = {
      ...usageResult(),
      quota_windows: [
        {
          provider_id: "acp:codex",
          provider_display_name: "Codex",
          window_id: "5h",
          window_label: "セッション (5h)",
          measure_kind: "exact_limit",
          used_percent: 32,
          remaining_percent: 68,
          source_kind: "official_telemetry",
          used_value: 51_390,
          value_unit: "tokens",
          resets_at_ms: NOW + 90 * 60_000,
        },
        {
          provider_id: "claude-cli",
          provider_display_name: "Claude",
          window_id: "5h",
          window_label: "セッション (5h)",
          measure_kind: "observed_window_only",
          source_kind: "observed_fallback",
          used_value: 250_000,
          value_unit: "tokens",
          resets_at_ms: NOW + 2 * 3_600_000,
        },
        {
          provider_id: "acp:gemini",
          provider_display_name: "Gemini",
          window_id: "5h",
          window_label: "セッション (5h)",
          measure_kind: "observed_window_only",
          source_kind: "observed_fallback",
          used_value: 0,
          value_unit: "tokens",
        },
      ],
    };
    const rpc = vi.fn(async () => withWindows);
    const { container } = render(<UsageQuotaTab workspace={workspace} activeSessionId="s-active" rpc={rpc as unknown as RpcCaller} />);
    await waitFor(() => expect(container.querySelector('[data-chart="quota-windows"]')).not.toBeNull());
    const section = container.querySelector('[data-chart="quota-windows"]') as HTMLElement;
    expect(within(section).getByText("Codex · セッション (5h)")).toBeTruthy();
    expect(within(section).getByRole("progressbar", { name: "Codex セッション (5h)" }).getAttribute("aria-valuenow")).toBe("32");
    expect(within(section).getByText(/32% 使用中 · 残り 68%/)).toBeTruthy();
    const claudeRow = section.querySelector('[data-quota-window="claude-cli:5h"]') as HTMLElement;
    expect(claudeRow).not.toBeNull();
    expect(within(claudeRow).queryByRole("progressbar")).toBeNull();
    expect(claudeRow.textContent).toContain("250k トークン");
    expect(claudeRow.textContent).not.toContain("%");
    // 0 消費かつ公式 % なしの枠はコンパクト表示から除外される
    expect(section.querySelector('[data-quota-window="acp:gemini:5h"]')).toBeNull();
    expect(screen.queryByText("上限を編集")).toBeNull();
  });

  it("AGY の複数グループ公式テレメトリ 4 枠は 0% 使用・100% 残りも含めてコンパクト行に描画する", async () => {
    const withAgyGroups: UsageSummaryResult = {
      ...usageResult(),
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
    };
    const rpc = vi.fn(async () => withAgyGroups);
    const { container } = render(<UsageQuotaTab workspace={workspace} activeSessionId="s-active" rpc={rpc as unknown as RpcCaller} />);
    await waitFor(() => expect(container.querySelector('[data-chart="quota-windows"]')).not.toBeNull());
    const section = container.querySelector('[data-chart="quota-windows"]') as HTMLElement;
    expect(section.querySelectorAll("[data-quota-window]")).toHaveLength(4);

    const unusedRow = section.querySelector('[data-quota-window="acp:agy:3p-5h"]') as HTMLElement;
    expect(within(unusedRow).getByText("AGY (ACP) · Claude and GPT models · 5h")).toBeTruthy();
    expect(within(unusedRow).getByRole("progressbar", { name: "AGY (ACP) Claude and GPT models · 5h" }).getAttribute("aria-valuenow")).toBe("0");
    expect(within(unusedRow).getByText("0% 使用中 · 残り 100%")).toBeTruthy();
    expect(unusedRow.textContent).not.toContain("↻");

    const weeklyRow = section.querySelector('[data-quota-window="acp:agy:gemini-weekly"]') as HTMLElement;
    expect(within(weeklyRow).getByText("AGY (ACP) · Gemini Models · Weekly")).toBeTruthy();
    expect(within(weeklyRow).getByRole("progressbar", { name: "AGY (ACP) Gemini Models · Weekly" }).getAttribute("aria-valuenow")).toBe("44");
    expect(within(weeklyRow).getByText(/44% 使用中 · 残り 56% · ↻ リセットまで 3日12時間/)).toBeTruthy();
  });

  it("gaugeLevel と periodStarts の境界", () => {
    expect(gaugeLevel(0.79)).toBe("ok");
    expect(gaugeLevel(0.8)).toBe("warn");
    expect(gaugeLevel(1)).toBe("over");
    const starts = periodStarts(new Date(2026, 11, 15, 13, 45));
    expect(starts.today_start_ms).toBe(new Date(2026, 11, 15).getTime());
    expect(starts.month_start_ms).toBe(new Date(2026, 11, 1).getTime());
  });
});

describe("RightInspectorPane（開いているビュー）", () => {
  it("ビューが無い間は共通ゾーンごと省略し、開くと区切り線の上の共通ゾーンに件数・状態ピル付きで表示する", () => {
    const { container } = renderPane();
    expect(container.querySelector('[data-scope="shared"]')).toBeNull();
    expect(scopeSections(container, "session")[0]).toBe("worktrees");

    const fileId = openFileView({ path: "/repo/src/App.tsx" }, { workspaceId: "ws1", sessionId: "s-active" });
    act(() => {
      openBrowserView({ kind: "url", url: "https://github.com/o/r" });
    });
    expect(scopeSections(container, "shared")).toEqual(["openViews"]);
    expect(scopeSections(container, "session")).toEqual(["worktrees", "terminals", "subagents"]);
    const shared = container.querySelector('[data-scope="shared"]') as HTMLElement;
    expect(within(shared).getByText("共通").className).toBe("nx-ri-scope-label");
    expect(shared.nextElementSibling?.className).toBe("nx-ri-scope-divider");
    expect(shared.nextElementSibling?.nextElementSibling?.getAttribute("data-scope")).toBe("session");
    const section = container.querySelector("[data-section='openViews']") as HTMLElement;
    expect(within(section).getByRole("button", { name: /開いているビュー/ }).textContent).toContain("2");
    expect(within(section).getAllByText("表示中")).toHaveLength(1);
    expect(within(section).queryByText("最小化中")).toBeNull();

    act(() => minimizeViews());
    expect(within(section).getAllByText("最小化中")).toHaveLength(2);

    fireEvent.click(within(section).getByRole("button", { name: /^App\.tsx/ }));
    expect(getOpenViewsState()).toMatchObject({ activeViewId: fileId, minimized: false });
    expect(within(section).getAllByText("表示中")).toHaveLength(1);

    fireEvent.click(within(section).getByRole("button", { name: "ビューを閉じる: github.com" }));
    expect(getOpenViewsState().views.map((view) => view.id)).toEqual([fileId]);
  });

  it("最小化中に最後の外部 URL ビューを閉じると隠れた子 WebView を破棄する", () => {
    const close = vi.fn(async () => undefined);
    window.__NEXUM_BROWSER__ = { close } as unknown as NexumBrowserBridge;
    try {
      openFileView({ path: "/repo/src/App.tsx" }, { workspaceId: "ws1", sessionId: "s-active" });
      openBrowserView({ kind: "url", url: "https://github.com/o/r" });
      minimizeViews();
      const { container } = renderPane();
      const section = container.querySelector("[data-section='openViews']") as HTMLElement;
      fireEvent.click(within(section).getByRole("button", { name: "ビューを閉じる: github.com" }));
      expect(close).toHaveBeenCalledTimes(1);
      fireEvent.click(within(section).getByRole("button", { name: "ビューを閉じる: App.tsx" }));
      expect(close).toHaveBeenCalledTimes(1);
    } finally {
      delete window.__NEXUM_BROWSER__;
    }
  });

  it("onActivateOpenView / onCloseOpenView 指定時はストア操作の代わりに委譲する", () => {
    const id = openBrowserView({ kind: "url", url: "https://github.com/o/r" });
    minimizeViews();
    const onActivateOpenView = vi.fn();
    const onCloseOpenView = vi.fn();
    const { container } = renderPane({ onActivateOpenView, onCloseOpenView });
    const section = container.querySelector("[data-section='openViews']") as HTMLElement;
    fireEvent.click(within(section).getByRole("button", { name: /^github\.com/ }));
    expect(onActivateOpenView).toHaveBeenCalledWith(id);
    fireEvent.click(within(section).getByRole("button", { name: "ビューを閉じる: github.com" }));
    expect(onCloseOpenView).toHaveBeenCalledWith(id);
    expect(getOpenViewsState().minimized).toBe(true);
  });

  it("Windows パス表記差でもアクティブセッションのワークツリーを強調し、存在しないセッション ID では選択案内を出す", () => {
    const { container } = renderPane({
      activeSessionId: "parent",
      sessions: [session({ session_id: "parent", title: "Win親", worktree_path: "d:/repo/feat/" })],
      worktrees: [
        { path: "D:\\repo\\main", branch: "main", is_main: true, is_bare: false, is_detached: false },
        { path: "D:\\repo\\feat", branch: "feat/win", is_main: false, is_bare: false, is_detached: false },
      ],
    });
    const rows = Array.from(container.querySelectorAll("[data-section='worktrees'] .nx-ri-row"));
    expect(rows[0].getAttribute("data-session-worktree")).toBe("true");
    expect(rows[0].textContent).toContain("feat/win");
    cleanup();

    const missing = renderPane({ activeSessionId: "missing-id", sessions: [session({ session_id: "parent" })] });
    expect(missing.container.querySelector("[data-section='terminals']")).toBeNull();
    expect(missing.getByText("セッションを選択すると、このセッション専用の項目を表示します。")).toBeTruthy();
  });

  it("同一ワークスペース内でセッションを切り替えても Worktree セクションを再マウントせず表示対象だけを更新する", () => {
    const s1 = session({ session_id: "s1", title: "セッション1", worktree_path: "/repo/main" });
    const s2 = session({ session_id: "s2", title: "セッション2", worktree_path: "/repo/feat" });
    const worktrees = [
      { path: "/repo/main", branch: "main", is_main: true, is_bare: false, is_detached: false },
      { path: "/repo/feat", branch: "feat", is_main: false, is_bare: false, is_detached: false },
    ];
    const { container, rerender, props } = renderPane({
      activeSessionId: "s1",
      sessions: [s1, s2],
      worktrees,
    });
    const worktreeSectionBefore = container.querySelector("[data-section='worktrees']");
    expect(worktreeSectionBefore).toBeTruthy();
    expect(container.querySelector("[data-section='worktrees'] .nx-ri-row")?.textContent).toContain("main");

    rerender(<RightInspectorPane {...props} activeSessionId="s2" />);
    const worktreeSectionAfter = container.querySelector("[data-section='worktrees']");
    // WorktreeTerminalTab の key がワークスペース単位のため同一 DOM ノードが維持される
    expect(worktreeSectionAfter).toBe(worktreeSectionBefore);
    expect(container.querySelector("[data-section='worktrees'] .nx-ri-row")?.textContent).toContain("feat");
  });

  it("SubagentsTasksSection は activeTimeline 更新を遅延評価してもタスク一覧を正しく追従表示する", () => {
    const s1 = session({ session_id: "s1", title: "親", status: "running" });
    const actions = makeActions();
    const tl1 = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, timestampMs: NOW, event: { kind: "turn_started", turn_id: "t1" } },
      {
        seqId: 2,
        timestampMs: NOW + 1,
        event: {
          kind: "tool_call_requested",
          turn_id: "t1",
          call_id: "c1",
          tool_name: "update_steps",
          arguments_json: JSON.stringify({ steps: [{ title: "初期タスク", status: "in_progress" }] }),
        },
      },
      { seqId: 3, timestampMs: NOW + 2, event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false } },
    ]);
    const tl2 = applyAgentEventsBatch(tl1, [
      {
        seqId: 4,
        timestampMs: NOW + 3,
        event: {
          kind: "tool_call_requested",
          turn_id: "t1",
          call_id: "c2",
          tool_name: "update_steps",
          arguments_json: JSON.stringify({
            steps: [
              { title: "初期タスク", status: "done" },
              { title: "次のタスク", status: "in_progress" },
            ],
          }),
        },
      },
      { seqId: 5, timestampMs: NOW + 4, event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c2", is_error: false } },
    ]);

    const { rerender } = render(
      <SubagentsTasksSection
        workspaceId="ws1"
        activeSessionId="s1"
        activeTimeline={tl1}
        sessions={[s1]}
        workflowRuns={[]}
        actions={actions}
      />,
    );
    expect(screen.getByText("初期タスク")).toBeTruthy();

    rerender(
      <SubagentsTasksSection
        workspaceId="ws1"
        activeSessionId="s1"
        activeTimeline={tl2}
        sessions={[s1]}
        workflowRuns={[]}
        actions={actions}
      />,
    );
    expect(screen.getByText("次のタスク")).toBeTruthy();
  });
});
