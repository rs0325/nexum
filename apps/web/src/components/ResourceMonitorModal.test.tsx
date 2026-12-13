import type { ProcessResourceEntry, SystemResourcesSnapshotResult } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import brand from "virtual:nexum-brand";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import { DaemonRpcError } from "../daemon-client/http";
import "../i18n";
import { deferred } from "../panels/remoteTestSupport";
import ResourceMonitorModal, { formatDuration, formatMemory, POLL_INTERVAL_MS } from "./ResourceMonitorModal";

const MiB = 1024 * 1024;

function proc(pid: number, ppid: number, name: string, overrides: Partial<ProcessResourceEntry> = {}): ProcessResourceEntry {
  return {
    pid,
    ppid,
    name,
    cpu_percent: 1,
    memory_bytes: 10 * MiB,
    uptime_secs: 60,
    depth: 0,
    command_line: `${name} --token=***`,
    ...overrides,
  };
}

const snapshot: SystemResourcesSnapshotResult = {
  captured_at_ms: Date.UTC(2026, 11, 13, 5, 25, 4),
  system: { total_cpu_percent: 24.5, logical_cpu_count: 8, total_memory_bytes: 32 * 1024 * MiB, used_memory_bytes: 8 * 1024 * MiB },
  daemon: { pid: 1042, daemon_name: "ignored", cpu_percent: 0.3, memory_bytes: 21 * MiB, uptime_ms: 3_723_000 },
  sessions: [
    {
      session_id: "s1",
      workspace_id: "w1",
      workspace_name: "repo",
      session_title: "Feature 実装",
      driver_id: "claude-cli",
      status: "running",
      total_cpu_percent: 16.8,
      total_memory_bytes: 400 * MiB,
      process_count: 3,
      in_process_harness: false,
      processes: [
        proc(21400, 1042, "claude", { cpu_percent: 1.2 }),
        proc(21510, 21400, "bash", { depth: 1, cpu_percent: 0 }),
        proc(21540, 21510, "rustc", { depth: 2, cpu_percent: 14.2, memory_bytes: 302 * MiB, uptime_secs: 44 }),
      ],
    },
    {
      session_id: "s2",
      workspace_id: "w1",
      workspace_name: "repo",
      session_title: "設計レビュー",
      driver_id: "builtin-harness",
      status: "idle",
      total_cpu_percent: 0.1,
      total_memory_bytes: 900 * MiB,
      process_count: 1,
      in_process_harness: true,
      processes: [proc(22010, 1042, "mcp-git", { cpu_percent: 0.1 })],
    },
    {
      session_id: "s3",
      workspace_id: "w2",
      workspace_name: "docs",
      session_title: "Alpha chat",
      driver_id: "builtin-harness",
      status: "idle",
      total_cpu_percent: 0,
      total_memory_bytes: 0,
      process_count: 0,
      in_process_harness: true,
      processes: [],
    },
  ],
  ptys: [
    {
      pty_id: "pty_8f2a",
      workspace_id: "w1",
      workspace_name: "repo",
      shell: "pwsh",
      cwd: "/work/repo",
      alive: true,
      total_cpu_percent: 1.7,
      total_memory_bytes: 102 * MiB,
      process_count: 1,
      processes: [proc(30000, 1042, "pwsh")],
    },
  ],
};

type Handler = (params: unknown) => unknown;

function mount(handlers: Partial<Record<string, Handler>> = {}) {
  const calls: { method: string; params: unknown }[] = [];
  const all: Record<string, Handler> = {
    "system.resources.snapshot": () => snapshot,
    "system.process.terminate": (params) => ({
      pid: (params as { pid: number }).pid,
      terminated: true,
      already_exited: false,
      signal_sent: "SIGTERM",
    }),
    ...handlers,
  } as Record<string, Handler>;
  const callRpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    return all[method](params);
  }) as RpcCaller;
  const onClose = vi.fn();
  const view = render(
    <CoreProvider value={{ store: new CoreStore(callRpc), connection: { callRpc } as DaemonConnection }}>
      <ResourceMonitorModal onClose={onClose} />
    </CoreProvider>,
  );
  const callsOf = (method: string) => calls.filter((c) => c.method === method).map((c) => c.params);
  return { view, onClose, callsOf };
}

const flush = () => act(() => vi.advanceTimersByTimeAsync(0));
const advance = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));

function groupNames(section: string): string[] {
  const heading = screen.getByRole("heading", { name: new RegExp(section) });
  return [...heading.parentElement!.querySelectorAll(".rm-group-header strong")].map((el) => el.textContent ?? "");
}

function setVisibility(state: DocumentVisibilityState) {
  Object.defineProperty(document, "visibilityState", { value: state, configurable: true });
  act(() => {
    document.dispatchEvent(new Event("visibilitychange"));
  });
}

describe("ResourceMonitorModal", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
  });

  it("初回取得でシステム全体・デーモン本体・エージェント合計のサマリを描画する", async () => {
    const { view, callsOf } = mount();
    expect(screen.getByText("リソース情報を計測しています…")).toBeTruthy();
    await flush();
    expect(callsOf("system.resources.snapshot")).toEqual([{}]);
    expect(view.container.querySelector("[data-resource-monitor-root]")).toBeTruthy();
    expect(screen.getByText("システム全体 (8 コア)")).toBeTruthy();
    expect(screen.getByText("24.5%")).toBeTruthy();
    expect(screen.getByText("8.0 GiB / 32.0 GiB")).toBeTruthy();
    expect(screen.getByText(`${brand.daemonName} 本体 (PID 1042)`)).toBeTruthy();
    expect(screen.getByText("01:02:03")).toBeTruthy();
    expect(screen.getByText("エージェント & ターミナル合計")).toBeTruthy();
    expect(screen.getByText("4 グループ / 5 プロセス")).toBeTruthy();
    expect(screen.getByText("エージェントセッション (3)")).toBeTruthy();
    expect(screen.getByText("ターミナル (PTY) (1)")).toBeTruthy();
  });

  it("セッションを展開すると子孫プロセスを表示し、インプロセスハーネスはバッジと案内を出す", async () => {
    mount();
    await flush();
    expect(screen.queryByText("rustc")).toBeNull();
    const feature = screen.getByRole("button", { name: /Feature 実装/ });
    expect(feature.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(feature);
    expect(feature.getAttribute("aria-expanded")).toBe("true");
    const row = screen.getByText("rustc").closest("tr")!;
    const cells = within(row);
    expect(cells.getByText("21540")).toBeTruthy();
    expect(cells.getByText("21510")).toBeTruthy();
    expect(cells.getByText("14.2%")).toBeTruthy();
    expect(cells.getByText("302.0 MiB")).toBeTruthy();
    expect(cells.getByText("00:00:44")).toBeTruthy();
    expect(cells.getByText("rustc --token=***")).toBeTruthy();

    const review = screen.getByRole("button", { name: /設計レビュー/ });
    expect(within(review).getByText(`インプロセス (${brand.daemonName} 共有)`)).toBeTruthy();
    fireEvent.click(review);
    expect(screen.getByText(new RegExp(`${brand.daemonName} \\(PID 1042\\) 内でインプロセス稼働`))).toBeTruthy();
    expect(screen.getByText("mcp-git")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: /Alpha chat/ }));
    expect(screen.getByText("現在起動中の子プロセスはありません。")).toBeTruthy();
  });

  it("CPU・メモリ・プロセス数・名前で並び替える", async () => {
    mount();
    await flush();
    expect(groupNames("エージェントセッション")).toEqual(["Feature 実装", "設計レビュー", "Alpha chat"]);
    const sort = screen.getByRole("combobox", { name: "並び替え" });
    fireEvent.change(sort, { target: { value: "memory" } });
    expect(groupNames("エージェントセッション")).toEqual(["設計レビュー", "Feature 実装", "Alpha chat"]);
    fireEvent.change(sort, { target: { value: "processes" } });
    expect(groupNames("エージェントセッション")).toEqual(["Feature 実装", "設計レビュー", "Alpha chat"]);
    fireEvent.change(sort, { target: { value: "name" } });
    expect(groupNames("エージェントセッション")).toEqual(["Alpha chat", "Feature 実装", "設計レビュー"]);
  });

  it("子プロセスの PID・名前で絞り込むと親を自動展開して一致行を強調し、親情報の一致は展開しない", async () => {
    mount();
    await flush();
    const search = screen.getByRole("searchbox", { name: /PID で検索/ });
    fireEvent.change(search, { target: { value: "21540" } });
    expect(groupNames("エージェントセッション")).toEqual(["Feature 実装"]);
    expect(screen.getByRole("button", { name: /Feature 実装/ }).getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByText("rustc").closest("tr")!.dataset.match).toBe("true");
    expect(screen.getByText("claude").closest("tr")!.dataset.match).toBe("false");
    expect(screen.getByText("ターミナル (PTY) (0)")).toBeTruthy();

    fireEvent.change(search, { target: { value: "  レビュー " } });
    expect(groupNames("エージェントセッション")).toEqual(["設計レビュー"]);
    expect(screen.getByRole("button", { name: /設計レビュー/ }).getAttribute("aria-expanded")).toBe("false");

    fireEvent.change(search, { target: { value: "/work/repo" } });
    expect(groupNames("^ターミナル")).toEqual(["pwsh"]);

    fireEvent.change(search, { target: { value: "zzz" } });
    expect(screen.getByText("条件に一致するプロセスまたはセッションがありません。")).toBeTruthy();
  });

  it("終了は確認カードで確定したときだけ実行し、直後にスナップショットを取り直して結果を通知する", async () => {
    const { callsOf } = mount();
    await flush();
    fireEvent.change(screen.getByRole("searchbox"), { target: { value: "rustc" } });
    fireEvent.click(screen.getByRole("button", { name: "終了 rustc (PID 21540)" }));
    const dialog = screen.getByRole("alertdialog");
    expect(within(dialog).getByText("プロセス rustc (PID 21540) を終了しますか？")).toBeTruthy();
    expect(within(dialog).getByText(/所属: Feature 実装 \(claude-cli\)/)).toBeTruthy();
    expect(within(dialog).getByText("rustc --token=***")).toBeTruthy();
    expect(within(dialog).getByText(/SIGKILL へ昇格/)).toBeTruthy();
    fireEvent.click(within(dialog).getByRole("button", { name: "キャンセル" }));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(callsOf("system.process.terminate")).toEqual([]);

    fireEvent.click(screen.getByRole("button", { name: "終了 rustc (PID 21540)" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "待機せず即座に強制終了する" }));
    fireEvent.click(screen.getByRole("button", { name: "プロセスを終了" }));
    await flush();
    expect(callsOf("system.process.terminate")).toEqual([{ pid: 21540, force: true }]);
    expect(callsOf("system.resources.snapshot")).toHaveLength(2);
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(screen.getByRole("status").textContent).toBe("PID 21540 を終了しました (SIGTERM)。");
  });

  it("終了が拒否されたら確認カードに翻訳済みエラーを表示する", async () => {
    const { callsOf } = mount({
      "system.process.terminate": () => {
        throw new DaemonRpcError({ code: "permission_denied", message: "pid 1 is not managed" });
      },
    });
    await flush();
    fireEvent.click(screen.getByRole("button", { name: /pwsh/ }));
    fireEvent.click(screen.getByRole("button", { name: "終了 pwsh (PID 30000)" }));
    fireEvent.click(screen.getByRole("button", { name: "プロセスを終了" }));
    await flush();
    expect(callsOf("system.process.terminate")).toEqual([{ pid: 30000 }]);
    const alert = within(screen.getByRole("alertdialog")).getByRole("alert");
    expect(alert.textContent).toContain("操作の権限がありません");
    expect(alert.textContent).toContain("pid 1 is not managed");
  });

  it("取得完了から 2 秒後に次回を予約する直列ポーリングで、未完了の間は次を発行しない", async () => {
    const pending = deferred<SystemResourcesSnapshotResult>();
    let slow = false;
    const { callsOf } = mount({ "system.resources.snapshot": () => (slow ? pending.promise : snapshot) });
    await flush();
    expect(callsOf("system.resources.snapshot")).toHaveLength(1);
    await advance(POLL_INTERVAL_MS - 1);
    expect(callsOf("system.resources.snapshot")).toHaveLength(1);
    slow = true;
    await advance(1);
    expect(callsOf("system.resources.snapshot")).toHaveLength(2);
    await advance(POLL_INTERVAL_MS * 5);
    expect(callsOf("system.resources.snapshot")).toHaveLength(2);
    slow = false;
    pending.resolve(snapshot);
    await flush();
    await advance(POLL_INTERVAL_MS);
    expect(callsOf("system.resources.snapshot")).toHaveLength(3);
  });

  it("自動更新を止めると予約しなくなり、今すぐ更新で 1 回だけ取得する", async () => {
    const { callsOf } = mount();
    await flush();
    fireEvent.click(screen.getByRole("checkbox", { name: "自動更新 (2秒)" }));
    expect(screen.getByRole("checkbox", { name: "一時停止中" })).toBeTruthy();
    await advance(POLL_INTERVAL_MS * 5);
    expect(callsOf("system.resources.snapshot")).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: "今すぐ更新" }));
    await flush();
    await advance(POLL_INTERVAL_MS * 5);
    expect(callsOf("system.resources.snapshot")).toHaveLength(2);
    expect(screen.getByText(/^更新: /)).toBeTruthy();
  });

  it("初回取得中に自動更新を OFF にしても初回スナップショットが描画され、以降の自動ポーリングだけ止まる", async () => {
    const pending = deferred<SystemResourcesSnapshotResult>();
    const { callsOf } = mount({ "system.resources.snapshot": () => pending.promise });
    await flush();
    fireEvent.click(screen.getByRole("checkbox", { name: "自動更新 (2秒)" }));
    pending.resolve(snapshot);
    await flush();
    expect(screen.queryByText("リソース情報を計測しています…")).toBeNull();
    expect(screen.getByText("システム全体 (8 コア)")).toBeTruthy();
    await advance(POLL_INTERVAL_MS * 5);
    expect(callsOf("system.resources.snapshot")).toHaveLength(1);
  });

  it("タブ非表示の間は休止し、表示に戻ると即時取得する", async () => {
    const { callsOf } = mount();
    await flush();
    setVisibility("hidden");
    await advance(POLL_INTERVAL_MS * 5);
    expect(callsOf("system.resources.snapshot")).toHaveLength(1);
    setVisibility("visible");
    await flush();
    expect(callsOf("system.resources.snapshot")).toHaveLength(2);
  });

  it("閉じた後はタイマーを止め、未完了の取得結果も破棄する", async () => {
    const pending = deferred<SystemResourcesSnapshotResult>();
    const { view, callsOf } = mount({ "system.resources.snapshot": () => pending.promise });
    await flush();
    view.unmount();
    pending.resolve(snapshot);
    await advance(POLL_INTERVAL_MS * 10);
    expect(callsOf("system.resources.snapshot")).toHaveLength(1);

    const second = mount();
    await flush();
    second.view.unmount();
    await advance(POLL_INTERVAL_MS * 10);
    expect(second.callsOf("system.resources.snapshot")).toHaveLength(1);
  });

  it("取得失敗は翻訳済みエラーで示し、Escape でモーダルを閉じる", async () => {
    const { onClose } = mount({
      "system.resources.snapshot": () => {
        throw new DaemonRpcError({ code: "internal_error", message: "sysinfo failed" });
      },
    });
    await flush();
    expect(screen.getByRole("alert").textContent).toContain("sysinfo failed");
    expect(screen.queryByText("リソース情報を計測しています…")).toBeNull();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("メモリ量と稼働時間を読みやすい単位で整形する", () => {
    expect(formatMemory(512)).toBe("512 B");
    expect(formatMemory(1536)).toBe("1.5 KiB");
    expect(formatMemory(3 * 1024 * MiB)).toBe("3.0 GiB");
    expect(formatDuration(59)).toBe("00:00:59");
    expect(formatDuration(90_061)).toBe("1d 01:01:01");
  });
});
