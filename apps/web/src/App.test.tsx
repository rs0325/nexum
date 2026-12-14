import type { DaemonEvent, NexumBootstrapConfig, SessionSummary } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { useEffect } from "react";
import brand from "virtual:nexum-brand";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { resetAppearanceSettingsForTests, saveBackgroundImage, setBackgroundMode } from "./appearance/appearanceStore";
import { DaemonConnection } from "./daemon-client";
import { AUTO_UPDATE_INTERVAL_MS, AUTO_UPDATE_STARTUP_DELAY_MS, resetDesktopUpdaterForTest } from "./desktop-updater";
import i18n, { LANGUAGE_STORAGE_KEY } from "./i18n";
import { glossaryStoreFor } from "./glossary/glossaryStore";
import { FakeWebSocket, jsonResponse } from "./test-support";
import { THEME_STORAGE_KEY } from "./theme";
import { resetRightPanePrefsForTests } from "./right-pane/rightPanePrefs";
import type { NewSessionRequest, RightInspectorPaneProps } from "./right-pane/types";
import { resetUiReadyForTest } from "./ui-ready";
import type { DockOpenRequest } from "./views/dockTypes";

const dockProps = vi.hoisted(() => [] as { workspaceId: string; openRequest: DockOpenRequest | null }[]);
const dockLifecycle = vi.hoisted(() => ({ mounts: 0, unmounts: 0 }));
vi.mock("./views/WorkspaceDockView", () => ({
  default: (props: { workspaceId: string; openRequest: DockOpenRequest | null }) => {
    dockProps.push(props);
    useEffect(() => {
      dockLifecycle.mounts++;
      return () => {
        dockLifecycle.unmounts++;
      };
    }, []);
    return (
      <div data-testid="dock">
        {props.workspaceId}
        <input aria-label="dock-state" />
      </div>
    );
  },
}));
const lazyLoads = vi.hoisted(() => ({ rightPane: 0, settings: 0, closeConfirm: 0 }));
const rightPaneProps = vi.hoisted(() => [] as RightInspectorPaneProps[]);
const sessionCreateProps = vi.hoisted(() => [] as Record<string, unknown>[]);
const playSound = vi.hoisted(() => vi.fn((_kind: string) => true));
vi.mock("./sound/soundSynth", () => ({ playNotificationSound: playSound }));
vi.mock("./right-pane/RightInspectorPane", () => {
  lazyLoads.rightPane++;
  return {
    default: (props: RightInspectorPaneProps) => {
      rightPaneProps.push(props);
      const request: NewSessionRequest = { workspaceId: "w1", worktreePath: "/work/alpha-wt", title: "Issue #1" };
      return (
        <aside data-testid="right-pane">
          <button type="button" onClick={props.onClose}>
            right-close
          </button>
          <button type="button" onClick={() => props.actions.requestNewSession(request)}>
            right-new-session
          </button>
        </aside>
      );
    },
  };
});
vi.mock("./settings/SettingsModal", () => {
  lazyLoads.settings++;
  return {
    default: ({ onClose }: { onClose: () => void }) => (
      <button type="button" data-testid="settings-modal" onClick={onClose}>
        settings-close
      </button>
    ),
  };
});
vi.mock("./desktop-close/CloseConfirmModal", () => {
  lazyLoads.closeConfirm++;
  return {
    default: ({ onClose }: { onClose: () => void }) => (
      <button type="button" data-testid="close-confirm" onClick={onClose}>
        close-confirm-close
      </button>
    ),
  };
});
vi.mock("./components/SessionCreateModal", () => ({
  default: (props: Record<string, unknown>) => {
    sessionCreateProps.push(props);
    return <div data-testid="session-create" />;
  },
}));
vi.mock("./views/WorkflowCanvasView", () => ({
  default: ({ workspaceId }: { workspaceId: string }) => <div data-testid="canvas">{workspaceId}</div>,
}));
vi.mock("./views/TriageInboxView", () => ({
  default: ({ focusAttentionId }: { focusAttentionId?: string | null }) => (
    <div data-testid="inbox">{focusAttentionId ?? ""}</div>
  ),
}));
vi.mock("./views/RemoteAuthGate", () => ({
  default: (props: { pairingToken: string | null; revoked: boolean; onAuthenticated: () => void }) => (
    <div data-testid="remote-auth-gate" data-revoked={props.revoked}>
      {props.pairingToken}
      <button type="button" onClick={props.onAuthenticated}>
        gate-done
      </button>
    </div>
  ),
}));
vi.mock("./views/RemoteSettingsModal", () => ({
  default: () => <div data-testid="remote-settings" />,
}));
vi.mock("./views/SessionImportModal", () => ({
  default: ({
    onClose,
    onOpenSession,
  }: {
    onClose: () => void;
    onOpenSession: (workspaceId: string, sessionId: string) => void;
  }) => (
    <>
      <button type="button" data-testid="session-import" onClick={() => onOpenSession("w1", "s1")}>
        import-open
      </button>
      <button type="button" data-testid="session-import-w2" onClick={() => onOpenSession("w2", "s2")}>
        import-open-w2
      </button>
      <button type="button" data-testid="session-import-close" onClick={onClose}>
        import-close
      </button>
    </>
  ),
}));
vi.mock("./components/UpdateModal", () => ({
  default: ({ onClose, initialSnapshot }: { onClose: () => void; initialSnapshot?: UpdaterStateSnapshot | null }) => (
    <button
      type="button"
      data-testid="update-modal"
      data-initial-status={initialSnapshot?.status ?? ""}
      data-initial-version={initialSnapshot?.availableVersion ?? ""}
      onClick={onClose}
    >
      update-close
    </button>
  ),
}));
vi.mock("./components/ResourceMonitorModal", () => ({
  default: ({ onClose }: { onClose: () => void }) => (
    <button type="button" data-testid="resource-monitor" onClick={onClose}>
      resources-close
    </button>
  ),
}));
vi.mock("./glossary/GlossaryModal", () => ({
  default: ({ request, onClose }: { request: { tab: string; term?: string }; onClose: () => void }) => (
    <button type="button" data-testid="glossary-modal" data-tab={request.tab} onClick={onClose}>
      glossary-close
    </button>
  ),
}));
vi.mock("./views/HarnessStudioView", () => ({
  default: ({ workspaceId }: { workspaceId: string }) => (
    <div data-testid="studio">
      {workspaceId}
      <input aria-label="studio-input" />
      <textarea aria-label="studio-textarea" />
      <select aria-label="studio-select">
        <option value="a" />
      </select>
    </div>
  ),
}));

const rpcResults: Record<string, unknown> = {
  "system.info": { app_name: "Nexum", daemon_name: "nexumd", version: "0.2", pid: 1, uptime_ms: 100 },
  "workspace.list": {
    workspaces: [
      { workspace_id: "w1", name: "alpha-repo", root_path: "/work/alpha", is_git_repo: true, created_at_ms: 1, updated_at_ms: 1 },
    ],
  },
  "driver.list": { drivers: [] },
  "session.list": {
    sessions: [
      {
        session_id: "s1",
        workspace_id: "w1",
        driver_id: "mock",
        title: "Fix login",
        status: "running",
        target: { kind: "local", working_dir: "/work/alpha" },
        created_at_ms: 1,
        updated_at_ms: 1,
      },
    ],
  },
  "pty.list": { ptys: [] },
  "attention.list": {
    items: [
      {
        attention_id: "a1",
        workspace_id: "w1",
        session_id: "s1",
        kind: "tool_approval",
        status: "pending",
        title: "Run tests",
        options: [],
        blocked_downstream_count: 0,
        created_at_ms: 1,
      },
    ],
  },
  "workflow.list": {
    runs: [
      {
        workflow_run_id: "r1",
        workspace_id: "w1",
        harness_name: "default",
        workflow_id: "pipeline",
        display_name: "Pipeline",
        goal_prompt: "goal",
        status: "running",
        stages: [],
        created_at_ms: 1,
        updated_at_ms: 1,
      },
    ],
  },
  "worktree.list": { worktrees: [{ path: "/work/alpha", branch: "develop", is_main: true, is_bare: false, is_detached: false }] },
};

describe("App", () => {
  afterEach(async () => {
    cleanup();
    resetUiReadyForTest();
    performance.clearMarks("nexum:ui-ready");
    performance.clearMarks("nexum:warm-ready");
    await i18n.changeLanguage("ja");
    delete window.__NEXUM_ON_UI_READY__;
    delete window.__NEXUM_ON_WARM_SHOWN__;
    delete window.__NEXUM_REPORT_WARM_READY__;
    delete window.__NEXUM_UPDATER__;
    delete window.__NEXUM_WINDOW__;
    delete window.__NEXUM_CLOSE__;
    resetDesktopUpdaterForTest();
    localStorage.clear();
    resetRightPanePrefsForTests();
    resetAppearanceSettingsForTests();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("初回描画後に nexum:ui-ready を 1 回だけ記録して通知する", async () => {
    const onReady = vi.fn();
    window.__NEXUM_ON_UI_READY__ = onReady;
    const { unmount } = render(<App connection={new DaemonConnection(null)} />);
    await act(() => new Promise((resolve) => requestAnimationFrame(resolve)));
    unmount();
    render(<App connection={new DaemonConnection(null)} />);
    await act(() => new Promise((resolve) => requestAnimationFrame(resolve)));

    expect(performance.getEntriesByName("nexum:ui-ready")).toHaveLength(1);
    expect(onReady).toHaveBeenCalledTimes(1);
    expect(onReady.mock.calls[0][0].uiReadyEpochMs).toEqual(expect.any(Number));
  });

  it("非同期ブートストラップ未解決の間は ui-ready を発火せず、解決後の rAF で通知する", async () => {
    const onReady = vi.fn();
    window.__NEXUM_ON_UI_READY__ = onReady;
    let resolveLoader!: (cfg: NexumBootstrapConfig | null) => void;
    const loader = vi.fn(() => new Promise<NexumBootstrapConfig | null>((r) => (resolveLoader = r)));
    const connection = new DaemonConnection(null, loader);

    render(<App connection={connection} />);
    await act(() => new Promise((resolve) => requestAnimationFrame(resolve)));
    expect(onReady).not.toHaveBeenCalled();

    resolveLoader(null);
    await act(async () => {
      await Promise.resolve();
      await new Promise((resolve) => requestAnimationFrame(resolve));
    });
    expect(onReady).toHaveBeenCalledTimes(1);
  });

  it("Warm 再表示イベントで resyncBootstrap と rAF 後の notifyWarmReady を実行する", async () => {
    const reportWarmReady = vi.fn();
    let warmCb: ((detail: { reopenSeq: number; hiddenBench?: boolean }) => void) | null = null;
    window.__NEXUM_ON_WARM_SHOWN__ = (cb) => {
      warmCb = cb;
      return () => {
        warmCb = null;
      };
    };
    window.__NEXUM_REPORT_WARM_READY__ = reportWarmReady;

    const connection = new DaemonConnection(null);
    const resyncSpy = vi.spyOn(connection, "resyncBootstrap").mockResolvedValue();

    render(<App connection={connection} />);
    expect(warmCb).not.toBeNull();

    await act(async () => {
      warmCb!({ reopenSeq: 7, hiddenBench: false });
      await new Promise((resolve) => requestAnimationFrame(resolve));
    });

    expect(resyncSpy).toHaveBeenCalledTimes(1);
    expect(performance.getEntriesByName("nexum:warm-ready")).toHaveLength(1);
    expect(reportWarmReady).toHaveBeenCalledTimes(1);
    expect(reportWarmReady.mock.calls[0][0]).toMatchObject({
      reopenSeq: 7,
      warmReadyEpochMs: expect.any(Number),
    });
  });

  it("可視 Warm 再表示では visibilityState が hidden でも rAF 完了を待ち、hiddenBench=true 時のみ setTimeout を使用する", async () => {
    const reportWarmReady = vi.fn();
    let warmCb: ((detail: { reopenSeq: number; hiddenBench?: boolean }) => void) | null = null;
    window.__NEXUM_ON_WARM_SHOWN__ = (cb) => {
      warmCb = cb;
      return () => {
        warmCb = null;
      };
    };
    window.__NEXUM_REPORT_WARM_READY__ = reportWarmReady;

    const rafCallbacks: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");

    const connection = new DaemonConnection(null);
    vi.spyOn(connection, "resyncBootstrap").mockResolvedValue();
    render(<App connection={connection} />);

    // hiddenBench: false は visibilityState === "hidden" でも setTimeout へ落ちず rAF を待つ
    act(() => {
      warmCb!({ reopenSeq: 11, hiddenBench: false });
    });
    await act(() => new Promise((resolve) => setTimeout(resolve, 10)));
    expect(reportWarmReady).not.toHaveBeenCalled();

    act(() => {
      while (rafCallbacks.length > 0) rafCallbacks.shift()!(0);
    });
    expect(reportWarmReady).toHaveBeenCalledTimes(1);
    expect(reportWarmReady.mock.calls[0][0]).toMatchObject({ reopenSeq: 11 });

    // hiddenBench: true のときのみ setTimeout(..., 0) で通知する
    act(() => {
      warmCb!({ reopenSeq: 12, hiddenBench: true });
    });
    await act(() => new Promise((resolve) => setTimeout(resolve, 10)));
    expect(reportWarmReady).toHaveBeenCalledTimes(2);
    expect(reportWarmReady.mock.calls[1][0]).toMatchObject({ reopenSeq: 12 });
  });

  it("初回ブートストラップ失敗後も再接続ボタンが有効でクリックにより復旧できる", async () => {
    const recoveredConfig: NexumBootstrapConfig = {
      daemon_http_url: "http://127.0.0.1:47820",
      daemon_ws_url: "ws://127.0.0.1:47820/ws",
      auth_token: "recovered-token",
    };
    let attempt = 0;
    const loader = vi.fn(async () => {
      attempt += 1;
      if (attempt === 1) throw new Error("initial bootstrap failed");
      return recoveredConfig;
    });
    const fetchMock = vi.fn(async (url: string) => {
      if (url.endsWith("/health")) {
        return new Response(JSON.stringify({ status: "ok", version: "0.1", pid: 1, uptime_ms: 100 }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response(
        JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          result: { app_name: "Nexum", daemon_name: "nexumd", version: "0.1", pid: 1, uptime_ms: 100 },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    });
    vi.stubGlobal("fetch", fetchMock);
    vi.stubGlobal(
      "WebSocket",
      class {
        onmessage: ((ev: { data: string }) => void) | null = null;
        onclose: (() => void) | null = null;
        close() {}
      },
    );

    const connection = new DaemonConnection(null, loader);
    render(<App connection={connection} />);

    await vi.waitFor(() => {
      expect(screen.getAllByText("initial bootstrap failed").length).toBeGreaterThan(0);
    });

    const reconnectButton = screen.getByRole("button", { name: "再接続" }) as HTMLButtonElement;
    expect(reconnectButton.disabled).toBe(false);

    fireEvent.click(reconnectButton);

    await vi.waitFor(() => {
      expect(loader).toHaveBeenCalledTimes(2);
      expect(loader).toHaveBeenLastCalledWith(true);
      expect(screen.getByText("http://127.0.0.1:47820")).toBeTruthy();
    });
    connection.stop();
  });

  async function renderHydrated(
    authToken = "t",
    props: { initialAttentionId?: string } = {},
    overrides: Record<string, unknown> = {},
  ) {
    const results = { ...rpcResults, ...overrides };
    dockProps.length = 0;
    dockLifecycle.mounts = 0;
    dockLifecycle.unmounts = 0;
    FakeWebSocket.instances = [];
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init?: RequestInit) => {
        if (url.endsWith("/health")) return jsonResponse({ status: "ok", version: "0.2", pid: 1, uptime_ms: 100 });
        const { method } = JSON.parse(String(init?.body)) as { method: string };
        return jsonResponse({ jsonrpc: "2.0", id: 1, result: results[method] });
      }),
    );
    const connection = new DaemonConnection({
      daemon_http_url: "http://127.0.0.1:47820",
      daemon_ws_url: "ws://127.0.0.1:47820/ws",
      auth_token: authToken,
    });
    render(<App connection={connection} {...props} />);
    await vi.waitFor(() => expect(FakeWebSocket.instances.length).toBeGreaterThan(0));
    act(() => {
      FakeWebSocket.latest.emit({
        seq_id: 3,
        timestamp_ms: 1,
        event: { type: "connected", server_version: "0.2", current_seq_id: 3 },
      });
    });

    await screen.findByText("session.list" in overrides ? "ワークスペースを追加してください" : "Fix login");
    return connection;
  }

  it("初回接続のハイドレーション後にサイドバーと遅延 Dock を表示し、セッション選択を Dock へ渡す", async () => {
    const connection = await renderHydrated();
    expect(screen.getAllByText("alpha-repo").length).toBeGreaterThan(0);
    expect((screen.getByRole("combobox", { name: "アクティブなワークスペース" }) as HTMLSelectElement).value).toBe("w1");
    expect(screen.getByRole("status").textContent).toContain("接続済み");
    expect(await screen.findByText("develop")).toBeTruthy();
    expect((await screen.findByTestId("dock")).textContent).toBe("w1");

    fireEvent.click(screen.getByText("Fix login"));
    await vi.waitFor(() =>
      expect(dockProps[dockProps.length - 1].openRequest?.ref).toEqual({ kind: "session", sessionId: "s1" }),
    );

    fireEvent.click(screen.getByRole("button", { name: "サイドバーの表示を切り替え" }));
    expect(screen.queryByText("Fix login")).toBeNull();
    connection.stop();
  });

  it("3 ビューをボタンと Alt+数字で即時に切り替え、往復しても Dock をアンマウントせず状態を保持する", async () => {
    const connection = await renderHydrated();
    const dockInput = (await screen.findByLabelText("dock-state")) as HTMLInputElement;
    fireEvent.change(dockInput, { target: { value: "kept" } });
    expect(dockLifecycle.mounts).toBe(1);

    // Inbox ボタンとサイドバーのセッション行に未処理件数のバッジを出す
    const inboxButton = within(screen.getByRole("group", { name: "表示ビュー" })).getByRole("button", { name: /Inbox/ });
    expect(inboxButton.textContent).toContain("1");
    expect(screen.getByTitle("未処理の要対応 1 件").textContent).toBe("1");

    fireEvent.click(screen.getByRole("button", { name: /Canvas/ }));
    expect((await screen.findByTestId("canvas")).textContent).toBe("w1");
    expect(screen.getByTestId("dock").closest(".workbench-layer")?.hasAttribute("hidden")).toBe(true);

    fireEvent.keyDown(window, { key: "3", code: "Digit3", altKey: true });
    await screen.findByTestId("inbox");
    expect(screen.queryByTestId("canvas")).toBeNull();

    // テキスト入力中の Alt+数字は切り替えない
    fireEvent.keyDown(dockInput, { key: "1", code: "Digit1", altKey: true });
    expect(screen.queryByTestId("inbox")).toBeTruthy();

    fireEvent.keyDown(window, { key: "1", code: "Digit1", altKey: true });
    expect(screen.queryByTestId("inbox")).toBeNull();
    expect(screen.getByTestId("dock").closest(".workbench-layer")?.hasAttribute("hidden")).toBe(false);
    expect(dockLifecycle).toEqual({ mounts: 1, unmounts: 0 });
    expect((screen.getByLabelText("dock-state") as HTMLInputElement).value).toBe("kept");

    // サイドバーからパネルを開くと Dock へ戻る
    fireEvent.click(screen.getByRole("button", { name: /Canvas/ }));
    fireEvent.click(screen.getByText("Fix login"));
    expect(screen.queryByTestId("canvas")).toBeNull();
    expect(dockLifecycle.unmounts).toBe(0);
    connection.stop();
  });

  it("ヘッダの Harness Studio ボタンで遅延ビューを開き、実行中ワークフロー数を示し、Alt+数字の 3 ビュー切替も維持する", async () => {
    const connection = await renderHydrated();
    const studioButton = screen.getByRole("button", { name: /Harness Studio/ });
    await vi.waitFor(() => expect(screen.getByLabelText("実行中のワークフロー 1 件").textContent).toBe("1"));
    expect(screen.queryByTestId("studio")).toBeNull();

    fireEvent.click(studioButton);
    expect((await screen.findByTestId("studio")).textContent).toBe("w1");
    expect(studioButton.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByTestId("dock").closest(".workbench-layer")?.hasAttribute("hidden")).toBe(true);

    // Studio の入力欄にフォーカスがある間の Alt+数字はビューを切り替えない。
    for (const label of ["studio-input", "studio-textarea", "studio-select"]) {
      const field = screen.getByLabelText(label);
      field.focus();
      for (const [key, code] of [["1", "Digit1"], ["2", "Digit2"], ["3", "Digit3"]]) {
        fireEvent.keyDown(field, { key, code, altKey: true });
      }
    }
    expect(screen.getByTestId("studio")).toBeTruthy();
    expect(studioButton.getAttribute("aria-pressed")).toBe("true");

    fireEvent.keyDown(window, { key: "2", code: "Digit2", altKey: true });
    await screen.findByTestId("canvas");
    expect(screen.queryByTestId("studio")).toBeNull();
    expect(dockLifecycle.unmounts).toBe(0);
    connection.stop();
  });

  it("モバイル下部ナビで Inbox・会話・ワークスペースドロワー・遠隔設定/取り込みを切り替える", async () => {
    const connection = await renderHydrated();
    const nav = within(screen.getByRole("navigation", { name: "モバイルナビゲーション" }));
    const inbox = nav.getByRole("button", { name: /Inbox/ });
    expect(within(inbox).getByLabelText("未処理 1 件").textContent).toBe("1");

    fireEvent.click(inbox);
    await screen.findByTestId("inbox");
    expect(inbox.getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(nav.getByRole("button", { name: "会話" }));
    expect(screen.queryByTestId("inbox")).toBeNull();

    const drawer = nav.getByRole("button", { name: "ワークスペース" });
    expect(drawer.getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(screen.getByRole("button", { name: "サイドバーを閉じる" }));
    expect(drawer.getAttribute("aria-pressed")).toBe("false");
    expect(screen.queryByText("Fix login")).toBeNull();
    fireEvent.click(drawer);
    expect(screen.getByText("Fix login")).toBeTruthy();

    fireEvent.click(nav.getByRole("button", { name: "その他" }));
    fireEvent.click(nav.getByRole("button", { name: "遠隔アクセス設定" }));
    await screen.findByTestId("remote-settings");
    fireEvent.click(nav.getByRole("button", { name: "その他" }));
    fireEvent.click(nav.getByRole("button", { name: "会話を引き継ぐ" }));
    fireEvent.click(await screen.findByTestId("session-import"));
    expect(screen.queryByTestId("session-import")).toBeNull();
    await vi.waitFor(() =>
      expect(dockProps[dockProps.length - 1].openRequest?.ref).toEqual({ kind: "session", sessionId: "s1" }),
    );
    connection.stop();
  });

  it("ワークスペース 0 件でもトップバー・ウェルカム CTA・サイドバーから引継ぎモーダルを開ける", async () => {
    const connection = await renderHydrated("t", {}, { "workspace.list": { workspaces: [] }, "session.list": { sessions: [] } });
    const entries = [
      () => document.querySelector<HTMLButtonElement>(".topbar-import")!,
      () => screen.getByRole("button", { name: "他のツールの会話を引き継ぐ" }),
      () => within(screen.getByRole("complementary")).getByRole("button", { name: "会話を引き継ぐ" }),
    ];
    for (const entry of entries) {
      fireEvent.click(entry());
      fireEvent.click(await screen.findByTestId("session-import-close"));
      expect(screen.queryByTestId("session-import")).toBeNull();
    }
    connection.stop();
  });

  it("引継ぎ先が別ワークスペースなら、そのワークスペースへ切り替えてから Dock でセッションを開く", async () => {
    const beta = { workspace_id: "w2", name: "beta-repo", root_path: "/work/beta", is_git_repo: false, created_at_ms: 1, updated_at_ms: 1 };
    const connection = await renderHydrated("t", {}, {
      "workspace.list": { workspaces: [(rpcResults["workspace.list"] as { workspaces: unknown[] }).workspaces[0], beta] },
    });
    await vi.waitFor(() => expect(dockProps[dockProps.length - 1]?.workspaceId).toBe("w1"));
    fireEvent.click(document.querySelector<HTMLButtonElement>(".topbar-import")!);
    fireEvent.click(await screen.findByTestId("session-import-w2"));
    await vi.waitFor(() => {
      const last = dockProps[dockProps.length - 1];
      expect(last.workspaceId).toBe("w2");
      expect(last.openRequest).toMatchObject({ workspaceId: "w2", ref: { kind: "session", sessionId: "s2" } });
    });
    expect((screen.getByRole("combobox", { name: "アクティブなワークスペース" }) as HTMLSelectElement).value).toBe("w2");
    connection.stop();
  });

  it("同一ワークスペース内のセッション切替で略語辞書のプロジェクト・セッション文脈を即時に同期する", async () => {
    const connection = await renderHydrated();
    const base = (rpcResults["session.list"] as { sessions: SessionSummary[] }).sessions[0];
    const second: SessionSummary = { ...base, session_id: "s2", title: "Second chat", project_id: "p1" };
    act(() => FakeWebSocket.latest.emit({ seq_id: 4, timestamp_ms: 4, event: { type: "session_updated", session: second } }));
    const glossary = glossaryStoreFor(connection);

    fireEvent.click(await screen.findByText("Second chat"));
    await vi.waitFor(() =>
      expect(glossary.getState()).toMatchObject({ workspaceId: "w1", projectId: "p1", sessionId: "s2" }),
    );
    fireEvent.click(screen.getByText("Fix login"));
    await vi.waitFor(() =>
      expect(glossary.getState()).toMatchObject({ workspaceId: "w1", projectId: null, sessionId: "s1" }),
    );
    connection.stop();
  });

  it("トップバーとモバイルナビからリソースモニターを開き、遠隔認証画面へ移ると閉じる", async () => {
    const connection = await renderHydrated("");
    expect(screen.queryByRole("button", { name: /利用可能/ })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "リソースモニター" }));
    fireEvent.click(await screen.findByTestId("resource-monitor", {}, { timeout: 3000 }));
    expect(screen.queryByTestId("resource-monitor")).toBeNull();

    const nav = within(screen.getByRole("navigation", { name: "モバイルナビゲーション" }));
    fireEvent.click(nav.getByRole("button", { name: "その他" }));
    fireEvent.click(nav.getByRole("button", { name: "リソースモニター" }));
    await screen.findByTestId("resource-monitor", {}, { timeout: 3000 });

    act(() => FakeWebSocket.latest.serverClose(4401));
    await screen.findByTestId("remote-auth-gate", {}, { timeout: 3000 });
    expect(screen.queryByTestId("resource-monitor")).toBeNull();
    connection.stop();
  });

  it("トップバーとモバイルナビから略語辞書モーダルを遅延表示し、遠隔認証画面へ移ると閉じる", async () => {
    const connection = await renderHydrated("");
    fireEvent.click(screen.getByRole("button", { name: "略語辞書・用語アシスト" }));
    const modal = await screen.findByTestId("glossary-modal", {}, { timeout: 3000 });
    expect(modal.getAttribute("data-tab")).toBe("settings");
    fireEvent.click(modal);
    expect(screen.queryByTestId("glossary-modal")).toBeNull();

    const nav = within(screen.getByRole("navigation", { name: "モバイルナビゲーション" }));
    fireEvent.click(nav.getByRole("button", { name: "その他" }));
    fireEvent.click(nav.getByRole("button", { name: "略語辞書・アシスト" }));
    await screen.findByTestId("glossary-modal", {}, { timeout: 3000 });

    act(() => FakeWebSocket.latest.serverClose(4401));
    await screen.findByTestId("remote-auth-gate", {}, { timeout: 3000 });
    expect(screen.queryByTestId("glossary-modal")).toBeNull();
    connection.stop();
  });

  describe("自動アップデート確認", () => {
    const idle: UpdaterStateSnapshot = {
      enabled: true,
      canAutoInstall: true,
      status: "idle",
      currentVersion: "1.3.0",
      availableVersion: null,
      releaseNotes: null,
      pubDate: null,
      downloadedBytes: 0,
      totalBytes: null,
      errorMessage: null,
      checkedAtEpochMs: null,
    };

    function installUpdater(checked: UpdaterStateSnapshot) {
      let push: (snapshot: UpdaterStateSnapshot) => void = () => {};
      const bridge = {
        getState: vi.fn(async () => idle),
        check: vi.fn(async () => checked),
        downloadAndInstall: vi.fn(async () => idle),
        onStateChange: vi.fn((cb: (snapshot: UpdaterStateSnapshot) => void) => {
          push = cb;
          return () => {};
        }),
      };
      window.__NEXUM_UPDATER__ = bridge;
      return { bridge, push: (snapshot: UpdaterStateSnapshot) => act(() => push(snapshot)) };
    }

    async function startApp() {
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"] });
      const view = render(<App connection={new DaemonConnection(null)} />);
      await act(() => vi.advanceTimersByTimeAsync(AUTO_UPDATE_STARTUP_DELAY_MS));
      return view;
    }

    afterEach(() => {
      vi.useRealTimers();
    });

    it("起動 5 秒後に更新を検出したらトップバーへ「v1.4 に更新」を出し、取得済みの状態でモーダルを開く", async () => {
      const { bridge, push } = installUpdater({ ...idle, status: "available", availableVersion: "1.4.0" });
      await startApp();
      expect(bridge.check).toHaveBeenCalledWith({ silent: true });

      const pill = screen.getByRole("button", { name: "v1.4 に更新" });
      vi.useRealTimers();
      fireEvent.click(pill);
      const modal = await screen.findByTestId("update-modal", {}, { timeout: 3000 });
      expect(modal.dataset.initialStatus).toBe("available");
      expect(modal.dataset.initialVersion).toBe("1.4.0");
      fireEvent.click(modal);
      expect(screen.queryByTestId("update-modal")).toBeNull();

      push({ ...idle, status: "downloading", availableVersion: "1.4.0", downloadedBytes: 50, totalBytes: 100 });
      expect(screen.getByRole("button", { name: "更新を取得中 50%" })).toBeTruthy();
      push({ ...idle, status: "up_to_date" });
      expect(screen.queryByRole("button", { name: /に更新|更新を取得中/ })).toBeNull();
    });

    it("最新版のときと英語表示の文言", async () => {
      const { bridge } = installUpdater({ ...idle, status: "up_to_date" });
      await startApp();
      expect(bridge.check).toHaveBeenCalledTimes(1);
      expect(screen.queryByRole("button", { name: /に更新/ })).toBeNull();
      cleanup();
      resetDesktopUpdaterForTest();

      installUpdater({ ...idle, status: "available", availableVersion: "1.4.1" });
      await i18n.changeLanguage("en");
      await startApp();
      expect(screen.getByRole("button", { name: "Update to v1.4.1" })).toBeTruthy();
    });

    it("モバイルナビは更新ありのとき「その他」へ通知ドットを付け、メニュー先頭からモーダルを開く", async () => {
      const { push } = installUpdater({ ...idle, status: "up_to_date" });
      await renderHydrated();
      const nav = within(screen.getByRole("navigation", { name: "モバイルナビゲーション" }));
      const more = nav.getByRole("button", { name: "その他" });
      expect(more.querySelector(".update-dot")).toBeNull();

      push({ ...idle, status: "available", availableVersion: "1.4.0" });
      expect(more.querySelector(".update-dot")).toBeTruthy();
      fireEvent.click(more);
      fireEvent.click(nav.getByRole("button", { name: "v1.4 に更新" }));
      const modal = await screen.findByTestId("update-modal", {}, { timeout: 3000 });
      expect(modal.dataset.initialVersion).toBe("1.4.0");
      expect(nav.queryByRole("button", { name: "遠隔アクセス設定" })).toBeNull();
    });

    it("Web・Remote PWA では自動確認せず更新ボタンも表示しない", async () => {
      await startApp();
      await act(() => vi.advanceTimersByTimeAsync(AUTO_UPDATE_INTERVAL_MS));
      expect(screen.queryByRole("button", { name: /に更新/ })).toBeNull();
      expect(document.querySelector(".update-pill")).toBeNull();
    });
  });

  it("起動 URL の要対応と Service Worker の nexum:open-attention で Triage Inbox の該当カードを開く", async () => {
    const container = new EventTarget();
    Object.defineProperty(navigator, "serviceWorker", { value: container, configurable: true });
    const connection = await renderHydrated("t", { initialAttentionId: "a1" });
    expect((await screen.findByTestId("inbox")).textContent).toBe("a1");

    fireEvent.click(within(screen.getByRole("group", { name: "表示ビュー" })).getByRole("button", { name: /Dock/ }));
    expect(screen.queryByTestId("inbox")).toBeNull();
    act(() => {
      container.dispatchEvent(new MessageEvent("message", { data: { type: "nexum:open-attention", attentionId: "a9" } }));
    });
    expect((await screen.findByTestId("inbox")).textContent).toBe("a9");
    delete (navigator as { serviceWorker?: unknown }).serviceWorker;
    connection.stop();
  });

  it("Cookie モードで WS Close 4401 を受けると遠隔認証画面へ戻り、認証完了で再接続する", async () => {
    const connection = await renderHydrated("");
    const reconnect = vi.spyOn(connection, "reconnect");
    act(() => FakeWebSocket.latest.serverClose(4401));

    const gate = await screen.findByTestId("remote-auth-gate");
    expect(gate.dataset.revoked).toBe("true");
    expect(screen.queryByTestId("dock")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "gate-done" }));
    expect(reconnect).toHaveBeenCalledTimes(1);
    connection.stop();
  });

  it("ペアリングトークンを受け取った場合は接続状態に関わらず遠隔認証画面を表示する", async () => {
    render(<App connection={new DaemonConnection(null)} pairingToken="pair-tok" />);
    expect((await screen.findByTestId("remote-auth-gate")).textContent).toContain("pair-tok");
  });

  it("ブランド名と SimVer を表示し、未設定時は接続案内を出す", () => {
    render(<App connection={new DaemonConnection(null)} />);
    expect(screen.getByText(brand.appName)).toBeTruthy();
    expect(screen.getByText(`v${brand.version}`)).toBeTruthy();
    expect(screen.getByRole("status").textContent).toContain("未設定");
    expect(screen.getByText(/VITE_NEXUM_AUTH_TOKEN/)).toBeTruthy();
  });

  it("ヘッダから言語とテーマを切り替え brand.cliName 由来のキーへ保存する", async () => {
    expect(LANGUAGE_STORAGE_KEY).toBe(`${brand.cliName}.language`);
    expect(THEME_STORAGE_KEY).toBe(`${brand.cliName}.theme`);

    render(<App connection={new DaemonConnection(null)} />);
    fireEvent.click(screen.getByRole("button", { name: "English" }));
    // 英語の翻訳は遅延チャンクから読み込んでから切り替わる。
    await vi.waitFor(() => expect(screen.getByRole("status").textContent).toContain("Not configured"));
    expect(document.documentElement.lang).toBe("en");
    expect(localStorage.getItem(LANGUAGE_STORAGE_KEY)).toBe("en");

    fireEvent.click(screen.getByRole("button", { name: "Switch to light theme" }));
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");
  });
  describe("v1.5 シェル統合", () => {
    function windowBridge(platform: NexumWindowBridge["platform"]) {
      let maximizeChanged: (maximized: boolean) => void = () => {};
      const bridge = {
        minimize: vi.fn(async () => {}),
        toggleMaximize: vi.fn(async () => {}),
        isMaximized: vi.fn(async () => false),
        startDragging: vi.fn(async () => {}),
        requestClose: vi.fn(async () => {}),
        platform,
        customTitlebar: true,
        onMaximizeChanged: vi.fn((cb: (maximized: boolean) => void) => {
          maximizeChanged = cb;
          return () => {};
        }),
      };
      window.__NEXUM_WINDOW__ = bridge;
      return { bridge, setMaximized: (value: boolean) => act(() => maximizeChanged(value)) };
    }

    it("Ctrl/Cmd+B で左サイドバー、Ctrl/Cmd+Alt+B で右ペインを独立に開閉し、入力中・IME 変換中は反応しない", async () => {
      const connection = await renderHydrated();
      expect(screen.getByText("Fix login")).toBeTruthy();
      fireEvent.keyDown(window, { code: "KeyB", key: "b", ctrlKey: true });
      expect(screen.queryByText("Fix login")).toBeNull();
      expect(localStorage.getItem(`${brand.cliName}.leftPaneOpen`)).toBe("false");
      fireEvent.keyDown(window, { code: "KeyB", key: "b", metaKey: true });
      expect(screen.getByText("Fix login")).toBeTruthy();

      fireEvent.keyDown(screen.getByLabelText("dock-state"), { code: "KeyB", key: "b", ctrlKey: true });
      fireEvent.keyDown(window, { code: "KeyB", key: "b", ctrlKey: true, isComposing: true });
      expect(screen.getByText("Fix login")).toBeTruthy();

      // 閉じている間は右ペインの遅延チャンクを読み込まない。
      expect(screen.queryByTestId("right-pane")).toBeNull();
      expect(lazyLoads.rightPane).toBe(0);
      fireEvent.keyDown(window, { code: "KeyB", key: "∫", ctrlKey: true, altKey: true });
      expect(await screen.findByTestId("right-pane")).toBeTruthy();
      expect(lazyLoads.rightPane).toBe(1);
      expect(screen.getByRole("button", { name: "右ペインの表示を切り替え" }).getAttribute("aria-pressed")).toBe("true");
      fireEvent.click(screen.getByText("right-close"));
      expect(screen.queryByTestId("right-pane")).toBeNull();
      expect(screen.getByText("Fix login")).toBeTruthy();
      connection.stop();
    });

    it("右ペインへ選択中ワークスペースに絞った一覧と操作を渡し、新規セッション要求に初期値を引き継ぐ", async () => {
      const beta = { workspace_id: "w2", name: "beta-repo", root_path: "/work/beta", is_git_repo: false, created_at_ms: 1, updated_at_ms: 1 };
      const connection = await renderHydrated("t", {}, {
        "workspace.list": { workspaces: [(rpcResults["workspace.list"] as { workspaces: unknown[] }).workspaces[0], beta] },
      });
      const base = (rpcResults["session.list"] as { sessions: SessionSummary[] }).sessions[0];
      const other: SessionSummary = { ...base, session_id: "s9", workspace_id: "w2", title: "Other" };
      act(() => FakeWebSocket.latest.emit({ seq_id: 4, timestamp_ms: 4, event: { type: "session_updated", session: other } }));
      await screen.findByText("Other");
      rightPaneProps.length = 0;

      fireEvent.click(screen.getByRole("button", { name: "右ペインの表示を切り替え" }));
      await screen.findByTestId("right-pane");
      await vi.waitFor(() => expect(rightPaneProps[rightPaneProps.length - 1].workflowRuns.length).toBe(1));
      const props = rightPaneProps[rightPaneProps.length - 1];
      expect(props.workspace?.workspace_id).toBe("w1");
      expect(props.sessions.map((session) => session.session_id)).toEqual(["s1"]);
      expect(props.worktrees.map((worktree) => worktree.branch)).toEqual(["develop"]);

      fireEvent.click(screen.getByText("right-new-session"));
      await screen.findByTestId("session-create");
      expect(sessionCreateProps[sessionCreateProps.length - 1]).toMatchObject({
        initialWorkspaceId: "w1",
        initialWorktreePath: "/work/alpha-wt",
        initialTitle: "Issue #1",
      });
      connection.stop();
    });

    it("トップバーの歯車とモバイルナビから遅延の統合設定モーダルを開き、モバイルナビから右インスペクターも開ける", async () => {
      const connection = await renderHydrated();
      expect(screen.queryByTestId("settings-modal")).toBeNull();
      expect(lazyLoads.settings).toBe(0);
      fireEvent.click(screen.getByRole("button", { name: "設定を開く" }));
      fireEvent.click(await screen.findByTestId("settings-modal", {}, { timeout: 3000 }));
      expect(lazyLoads.settings).toBe(1);
      expect(screen.queryByTestId("settings-modal")).toBeNull();

      const nav = within(screen.getByRole("navigation", { name: "モバイルナビゲーション" }));
      fireEvent.click(nav.getByRole("button", { name: "その他" }));
      fireEvent.click(nav.getByRole("button", { name: "設定を開く" }));
      await screen.findByTestId("settings-modal", {}, { timeout: 3000 });
      fireEvent.click(nav.getByRole("button", { name: "その他" }));
      fireEvent.click(nav.getByRole("button", { name: "インスペクター" }));
      expect(await screen.findByTestId("right-pane")).toBeTruthy();
      connection.stop();
    });

    it("Windows のカスタムタイトルバーは空き領域でドラッグ・ダブルクリックで最大化し、右端の操作ボタンで最小化・最大化・閉じるを要求する", async () => {
      const { bridge, setMaximized } = windowBridge("windows");
      const connection = await renderHydrated();
      const topbar = document.querySelector<HTMLElement>(".topbar")!;
      expect(topbar.dataset.titlebar).toBe("windows");
      expect(topbar.hasAttribute("data-tauri-drag-region")).toBe(false);

      fireEvent.mouseDown(screen.getByText(brand.appName), { button: 0, detail: 1 });
      expect(bridge.startDragging).toHaveBeenCalledTimes(1);
      fireEvent.mouseDown(topbar, { button: 0, detail: 2 });
      expect(bridge.toggleMaximize).toHaveBeenCalledTimes(1);
      fireEvent.mouseDown(screen.getByRole("button", { name: "設定を開く" }), { button: 0, detail: 1 });
      fireEvent.mouseDown(topbar, { button: 2, detail: 1 });
      expect(bridge.startDragging).toHaveBeenCalledTimes(1);

      fireEvent.click(screen.getByRole("button", { name: "最小化" }));
      expect(bridge.minimize).toHaveBeenCalledTimes(1);
      fireEvent.click(screen.getByRole("button", { name: "最大化" }));
      expect(bridge.toggleMaximize).toHaveBeenCalledTimes(2);
      setMaximized(true);
      expect(screen.getByRole("button", { name: "元に戻す" })).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "閉じる" }));
      expect(bridge.requestClose).toHaveBeenCalledTimes(1);
      connection.stop();
    });

    it("macOS は信号機の余白だけ確保して操作ボタンを出さず、ブラウザではタイトルバー扱いしない", async () => {
      windowBridge("macos");
      const connection = await renderHydrated();
      expect(document.querySelector<HTMLElement>(".topbar")!.dataset.titlebar).toBe("macos");
      expect(document.querySelector(".window-controls")).toBeNull();
      connection.stop();
      cleanup();
      delete window.__NEXUM_WINDOW__;

      const web = await renderHydrated();
      const topbar = document.querySelector<HTMLElement>(".topbar")!;
      expect(topbar.dataset.titlebar).toBeUndefined();
      expect(topbar.hasAttribute("data-tauri-drag-region")).toBe(false);
      expect(screen.queryByRole("button", { name: "最小化" })).toBeNull();
      web.stop();
    });

    it("デスクトップの閉鎖要求で遅延の閉じ方ダイアログを表示し、アンマウントで購読を解除する", async () => {
      const unsubscribe = vi.fn();
      let request: () => void = () => {};
      window.__NEXUM_CLOSE__ = {
        getBehavior: vi.fn(async () => ({ behavior: "ask" as const })),
        setBehavior: vi.fn(async (behavior: DesktopCloseBehavior) => ({ behavior })),
        executeAction: vi.fn(async () => {}),
        onCloseRequested: vi.fn((cb: () => void) => {
          request = cb;
          return unsubscribe;
        }),
      };
      const view = render(<App connection={new DaemonConnection(null)} />);
      expect(screen.queryByTestId("close-confirm")).toBeNull();
      expect(lazyLoads.closeConfirm).toBe(0);
      act(() => request());
      fireEvent.click(await screen.findByTestId("close-confirm", {}, { timeout: 3000 }));
      expect(screen.queryByTestId("close-confirm")).toBeNull();
      view.unmount();
      expect(unsubscribe).toHaveBeenCalledTimes(1);
    });

    it("ライブ受信の完了・要対応・エラーで通知音を鳴らし、キャンセルでは鳴らさない", async () => {
      const connection = await renderHydrated();
      playSound.mockClear();
      const emit = (seq: number, event: DaemonEvent) =>
        act(() => FakeWebSocket.latest.emit({ seq_id: seq, timestamp_ms: seq, event }));
      const finished = (seq: number, stop: "completed" | "cancelled" | "error") =>
        emit(seq, { type: "agent_event", session_id: "s1", event: { kind: "turn_finished", turn_id: `t${seq}`, stop_reason: stop } });
      finished(4, "completed");
      finished(5, "cancelled");
      finished(6, "error");
      emit(7, { type: "agent_event", session_id: "s1", event: { kind: "session_error", code: "E", message: "boom" } });
      emit(8, {
        type: "attention_created",
        item: { ...(rpcResults["attention.list"] as { items: Extract<DaemonEvent, { type: "attention_created" }>["item"][] }).items[0], attention_id: "a2" },
      });
      expect(playSound.mock.calls.map(([kind]) => kind)).toEqual(["complete", "error", "error", "attention"]);
      connection.stop();
    });

    it("カスタム背景が有効なビューだけ背景レイヤーを敷き、前面と区別できる属性を付ける", async () => {
      const connection = await renderHydrated();
      const dockLayer = document.querySelector<HTMLElement>('.workbench-layer[data-view="dock"]')!;
      expect(dockLayer.dataset.hasCustomBg).toBeUndefined();
      expect(dockLayer.querySelector(".view-bg-layer")).toBeNull();

      await act(async () => {
        setBackgroundMode("unified");
        await saveBackgroundImage("unified", new File([new Uint8Array([137, 80, 78, 71])], "bg.png", { type: "image/png" }));
      });
      expect(dockLayer.dataset.hasCustomBg).toBe("true");
      connection.stop();
    });

    it("別ワークスペースへ切り替えると右ペインへ前のワークスペースの選択セッションを渡さない", async () => {
      const beta = { workspace_id: "w2", name: "beta-repo", root_path: "/work/beta", is_git_repo: false, created_at_ms: 1, updated_at_ms: 1 };
      const connection = await renderHydrated("t", {}, {
        "workspace.list": { workspaces: [(rpcResults["workspace.list"] as { workspaces: unknown[] }).workspaces[0], beta] },
      });
      fireEvent.click(screen.getByText("Fix login"));
      fireEvent.click(screen.getByRole("button", { name: "右ペインの表示を切り替え" }));
      await screen.findByTestId("right-pane");
      await vi.waitFor(() => expect(rightPaneProps[rightPaneProps.length - 1].activeSessionId).toBe("s1"));

      fireEvent.change(screen.getByRole("combobox", { name: "アクティブなワークスペース" }), { target: { value: "w2" } });
      await vi.waitFor(() => expect(rightPaneProps[rightPaneProps.length - 1].workspace?.workspace_id).toBe("w2"));
      expect(rightPaneProps.filter((props) => props.workspace?.workspace_id === "w2").map((props) => props.activeSessionId)).not.toContain("s1");
      expect(rightPaneProps[rightPaneProps.length - 1].activeSessionId).toBeNull();
      expect(glossaryStoreFor(connection).getState()).toMatchObject({ workspaceId: "w2", projectId: null, sessionId: null });
      connection.stop();
    });
  });
});
