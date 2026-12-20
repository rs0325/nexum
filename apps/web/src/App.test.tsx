import type { DaemonEvent, NexumBootstrapConfig, PeerSessionRecord, PeerWorkspaceRecord, SessionSummary } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { useEffect, useImperativeHandle, type ReactNode, type Ref } from "react";
import brand from "virtual:nexum-brand";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import {
  saveBackgroundImage,
  setAssistantCardOpacity,
  setBackgroundMode,
  setPromptCardOpacity,
} from "./appearance/appearanceActions";
import { resetAppearanceSettingsForTests } from "./appearance/appearanceStore";
import { DaemonConnection } from "./daemon-client";
import { AUTO_UPDATE_INTERVAL_MS, AUTO_UPDATE_STARTUP_DELAY_MS, resetDesktopUpdaterForTest } from "./desktop-updater";
import i18n, { LANGUAGE_STORAGE_KEY } from "./i18n";
import { glossaryStoreFor } from "./glossary/glossaryStore";
import { FakeWebSocket, jsonResponse } from "./test-support";
import { THEME_STORAGE_KEY } from "./theme";
import { getPromptSettings, resetPromptSettingsForTests } from "./composer/promptSettingsStore";
import { activateView, getOpenViewsState, resetOpenViews, type OpenViewsState } from "./open-views/openViewsStore";
import type { OpenViewsSidebarProps } from "./open-views/OpenViewsSidebar";
import { resetRightPanePrefsForTests } from "./right-pane/rightPanePrefs";
import type { SettingsModalProps, SettingsTab } from "./settings/SettingsModal";
import type { NewSessionRequest, RightInspectorPaneProps } from "./right-pane/types";
import { resetUiReadyForTest } from "./ui-ready";
import type { DockOpenRequest, SessionShellActions } from "./views/dockTypes";
import type { DockLayoutSessions, WorkspaceDockHandle } from "./views/WorkspaceDockView";

interface DockMockProps {
  workspaceId: string;
  openRequest: DockOpenRequest | null;
  sessionShellActions?: SessionShellActions;
  onLayoutSessionsChange?: (snapshot: DockLayoutSessions) => void;
  ref?: Ref<WorkspaceDockHandle>;
}
const dockProps = vi.hoisted(() => [] as DockMockProps[]);
const dockLifecycle = vi.hoisted(() => ({ mounts: 0, unmounts: 0 }));
const dockHandle = vi.hoisted(() => ({ openPanel: vi.fn(), splitActivePane: vi.fn(), closeActivePane: vi.fn(), multi: false }));
vi.mock("./views/WorkspaceDockView", () => ({
  default: (props: DockMockProps) => {
    dockProps.push(props);
    useImperativeHandle(props.ref, () => dockHandle, []);
    useEffect(() => {
      dockLifecycle.mounts++;
      return () => {
        dockLifecycle.unmounts++;
      };
    }, []);
    return (
      <div data-testid="dock">
        <span>{props.workspaceId}</span>
        <input aria-label="dock-state" />
        <div className="nx-split-root" data-multi={dockHandle.multi}>
          <div className="agent-panel" data-session-id="s1">
            <div className="timeline">
              <p data-testid="timeline-text">API</p>
              <p data-testid="timeline-long">{"x".repeat(40)}</p>
            </div>
            <div className="composer" data-composer-session-id="s1">
              <textarea aria-label="composer-input" />
            </div>
          </div>
        </div>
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
const settingsProps = vi.hoisted(() => [] as SettingsModalProps[]);
vi.mock("./settings/SettingsModal", () => {
  lazyLoads.settings++;
  return {
    default: (props: SettingsModalProps) => {
      settingsProps.push(props);
      const renderers: Partial<Record<SettingsTab, (() => ReactNode) | undefined>> = {
        keybindings: props.renderKeybindingsTab,
        glossary: props.renderGlossaryTab,
        remoteAccess: props.renderRemoteAccessTab,
        import: props.renderImportTab,
        about: props.renderAboutTab,
      };
      const renderTab = renderers[props.initialTab ?? "general"];
      return (
        <div data-testid="settings-modal" data-tab={props.initialTab ?? "general"}>
          <button type="button" onClick={props.onClose}>
            settings-close
          </button>
          {renderTab?.()}
        </div>
      );
    },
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
const canvasProps = vi.hoisted(() => [] as { workspaceId: string; activeSessionId?: string | null; onOpenSession?: (w: string, s: string) => void }[]);
vi.mock("./views/WorkflowCanvasView", () => ({
  default: (props: { workspaceId: string; activeSessionId?: string | null; onOpenSession?: (w: string, s: string) => void }) => {
    canvasProps.push(props);
    return <div data-testid="canvas">{props.workspaceId}</div>;
  },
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
const glossaryRequests = vi.hoisted(() => [] as unknown[]);
vi.mock("./glossary/GlossaryModal", () => ({
  default: ({ request, onClose }: { request: { tab: string; term?: string }; onClose: () => void }) => {
    glossaryRequests.push(request);
    return (
      <>
        <button type="button" data-testid="glossary-modal" data-tab={request.tab} onClick={onClose}>
          glossary-close
        </button>
        <input aria-label="glossary-draft" />
      </>
    );
  },
}));
const modalProps = vi.hoisted(() => ({}) as Record<string, Record<string, unknown>>);
function modalMock(testId: string) {
  return {
    default: (props: Record<string, unknown> & { onClose: () => void }) => {
      modalProps[testId] = props;
      return (
        <button type="button" data-testid={testId} onClick={props.onClose}>
          {testId}-close
        </button>
      );
    },
  };
}
vi.mock("./modals/HarnessSettingsModal", () => modalMock("harness-modal"));
vi.mock("./modals/UsageModal", () => modalMock("usage-modal"));
vi.mock("./modals/GithubModal", () => modalMock("github-modal"));
vi.mock("./modals/RemoteToolsModal", () => modalMock("remote-tools-modal"));
vi.mock("./file-viewer/FileViewerModal", () => modalMock("file-viewer"));
vi.mock("./browser/IntegratedBrowserModal", () => modalMock("integrated-browser"));
vi.mock("./components/AboutNoticesModal", () => modalMock("about-notices"));
vi.mock("./keybindings/KeybindingsSettingsPanel", () => ({ default: () => <div data-testid="keybindings-panel" /> }));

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
    resetPromptSettingsForTests();
    resetOpenViews();
    settingsProps.length = 0;
    canvasProps.length = 0;
    dockHandle.multi = false;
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

  function stubStartupDaemon(failMethod: string | null = null) {
    FakeWebSocket.instances = [];
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init?: RequestInit) => {
        if (url.endsWith("/health")) return jsonResponse({ status: "ok", version: "0.2", pid: 1, uptime_ms: 100 });
        const { method } = JSON.parse(String(init?.body)) as { method: string };
        if (method === failMethod) {
          return jsonResponse({ jsonrpc: "2.0", id: 1, error: { code: -32603, message: "hydrate boom" } });
        }
        return jsonResponse({ jsonrpc: "2.0", id: 1, result: rpcResults[method] });
      }),
    );
    return new DaemonConnection({
      daemon_http_url: "http://127.0.0.1:47820",
      daemon_ws_url: "ws://127.0.0.1:47820/ws",
      auth_token: "t",
    });
  }

  function expectStartupSplashOnly() {
    const splash = document.querySelector('[data-startup-splash="true"]');
    expect(splash).not.toBeNull();
    expect(splash?.querySelector("svg.nx-startup-logo")).not.toBeNull();
    expect(document.querySelector(".topbar")).toBeNull();
    expect(screen.queryByRole("heading", { name: "デーモン" })).toBeNull();
    expect(screen.queryByRole("heading", { name: "接続" })).toBeNull();
  }

  function emitConnected() {
    act(() => {
      FakeWebSocket.latest.emit({
        seq_id: 3,
        timestamp_ms: 1,
        event: { type: "connected", server_version: "0.2", current_seq_id: 3 },
      });
    });
  }

  it("初回起動中はハイドレーション完了まで中央ロゴのスプラッシュだけを表示し、完了後に Workbench へ切り替える", async () => {
    const connection = stubStartupDaemon();
    render(<App connection={connection} />);
    expectStartupSplashOnly();

    await vi.waitFor(() => expect(FakeWebSocket.instances.length).toBeGreaterThan(0));
    expectStartupSplashOnly();

    emitConnected();
    expectStartupSplashOnly();

    await screen.findByText("Fix login");
    expect(document.querySelector('[data-startup-splash="true"]')).toBeNull();
    expect(document.querySelector(".topbar")).not.toBeNull();
    connection.stop();
  });

  it("起動時のハイドレーション失敗では診断付きの接続状態ページと再接続ボタンへ切り替える", async () => {
    const connection = stubStartupDaemon("workspace.list");
    render(<App connection={connection} />);
    await vi.waitFor(() => expect(FakeWebSocket.instances.length).toBeGreaterThan(0));
    emitConnected();

    expect(await screen.findByText(/hydrate boom/)).toBeTruthy();
    expect(document.querySelector('[data-startup-splash="true"]')).toBeNull();
    expect(document.querySelector(".topbar")).not.toBeNull();
    expect(screen.getByRole("heading", { name: "デーモン" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "再接続" })).toBeTruthy();
    connection.stop();
  });

  it("接続先未設定ではスプラッシュを出さず接続状態ページを表示する", () => {
    render(<App connection={new DaemonConnection(null)} />);
    expect(document.querySelector('[data-startup-splash="true"]')).toBeNull();
    expect(screen.getByRole("heading", { name: "接続" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "再接続" })).toBeTruthy();
  });

  it("起動が 12 秒を超えて完了しない場合は接続状態ページへ切り替える", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      const connection = stubStartupDaemon();
      render(<App connection={connection} />);
      expectStartupSplashOnly();

      act(() => {
        vi.advanceTimersByTime(12_000);
      });
      expect(document.querySelector('[data-startup-splash="true"]')).toBeNull();
      expect(screen.getByRole("heading", { name: "デーモン" })).toBeTruthy();
      expect(screen.getByRole("button", { name: "再接続" })).toBeTruthy();
      connection.stop();
    } finally {
      vi.useRealTimers();
    }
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

    const workspacesOverride = overrides["workspace.list"] as { workspaces: unknown[] } | undefined;
    await screen.findByText(
      workspacesOverride && workspacesOverride.workspaces.length === 0 ? "ワークスペースを追加してください" : "Fix login",
    );
    return connection;
  }

  it("初回接続のハイドレーション後にサイドバーと遅延 Dock を表示し、セッション選択を Dock へ渡す", async () => {
    const connection = await renderHydrated();
    expect(screen.getAllByText("alpha-repo").length).toBeGreaterThan(0);
    // 左上のワークスペース切替は廃止し、サイドバーのグループで切り替える。
    expect(screen.queryByRole("combobox", { name: "アクティブなワークスペース" })).toBeNull();
    expect(screen.getByRole("status").textContent).toContain("接続済み");
    expect(await screen.findByText("develop")).toBeTruthy();
    expect((await screen.findByTestId("dock")).firstChild?.textContent).toBe("w1");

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

  it("ハーネス設定ボタンで遅延モーダルを開いて実行中ワークフロー数を示し、ビューは Dock / Canvas / Inbox の 3 つに限る", async () => {
    const connection = await renderHydrated();
    const views = within(screen.getByRole("group", { name: "表示ビュー" })).getAllByRole("button");
    expect(views.map((button) => button.textContent?.replace(/\d+$/, ""))).toEqual(["Dock", "Canvas", "Inbox"]);
    const harness = screen.getByRole("button", { name: "ハーネス設定" });
    await vi.waitFor(() => expect(within(harness).getByLabelText("実行中のワークフロー 1 件").textContent).toBe("1"));
    expect(screen.queryByTestId("harness-modal")).toBeNull();

    fireEvent.click(harness);
    fireEvent.click(await screen.findByTestId("harness-modal"));
    expect(modalProps["harness-modal"].workspaceId).toBe("w1");
    expect(screen.queryByTestId("harness-modal")).toBeNull();
    expect(screen.getByTestId("dock").closest(".workbench-layer")?.hasAttribute("hidden")).toBe(false);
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

    // 遠隔アクセス設定・引継ぎは設定モーダルの該当タブへ埋め込む。
    fireEvent.click(nav.getByRole("button", { name: "その他" }));
    fireEvent.click(nav.getByRole("button", { name: "遠隔アクセス設定" }));
    expect((await screen.findByTestId("settings-modal")).dataset.tab).toBe("remoteAccess");
    expect((await screen.findByTestId("remote-settings")).closest(".nx-settings-embedded-host")).toBeTruthy();
    fireEvent.click(nav.getByRole("button", { name: "その他" }));
    fireEvent.click(nav.getByRole("button", { name: "会話を引き継ぐ" }));
    await vi.waitFor(() => expect(screen.getByTestId("settings-modal").dataset.tab).toBe("import"));
    fireEvent.click(await screen.findByTestId("session-import"));
    expect(screen.queryByTestId("session-import")).toBeNull();
    expect(screen.queryByTestId("settings-modal")).toBeNull();
    await vi.waitFor(() =>
      expect(dockProps[dockProps.length - 1].openRequest?.ref).toEqual({ kind: "session", sessionId: "s1" }),
    );
    connection.stop();
  });

  it("ワークスペース 0 件ではウェルカム CTA から設定モーダルの引継ぎタブを開き、トップバー・サイドバーには引継ぎボタンを置かない", async () => {
    const connection = await renderHydrated("t", {}, { "workspace.list": { workspaces: [] }, "session.list": { sessions: [] } });
    expect(document.querySelector(".topbar-import")).toBeNull();
    expect(within(screen.getByRole("complementary")).queryByRole("button", { name: "会話を引き継ぐ" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "他のツールの会話を引き継ぐ" }));
    expect((await screen.findByTestId("settings-modal")).dataset.tab).toBe("import");
    fireEvent.click(await screen.findByTestId("session-import-close"));
    fireEvent.click(screen.getByText("settings-close"));
    expect(screen.queryByTestId("settings-modal")).toBeNull();
    connection.stop();
  });

  it("引継ぎ先が別ワークスペースなら、そのワークスペースへ切り替えてから Dock でセッションを開く", async () => {
    const beta = { workspace_id: "w2", name: "beta-repo", root_path: "/work/beta", is_git_repo: false, created_at_ms: 1, updated_at_ms: 1 };
    const connection = await renderHydrated("t", {}, {
      "workspace.list": { workspaces: [(rpcResults["workspace.list"] as { workspaces: unknown[] }).workspaces[0], beta] },
    });
    await vi.waitFor(() => expect(dockProps[dockProps.length - 1]?.workspaceId).toBe("w1"));
    const nav = within(screen.getByRole("navigation", { name: "モバイルナビゲーション" }));
    fireEvent.click(nav.getByRole("button", { name: "その他" }));
    fireEvent.click(nav.getByRole("button", { name: "会話を引き継ぐ" }));
    fireEvent.click(await screen.findByTestId("session-import-w2"));
    await vi.waitFor(() => {
      const last = dockProps[dockProps.length - 1];
      expect(last.workspaceId).toBe("w2");
      expect(last.openRequest).toMatchObject({ workspaceId: "w2", ref: { kind: "session", sessionId: "s2" } });
    });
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

  it("ピアセッションからの辞書登録要求はスコープ付き ID を除き、自端末の文脈へフォールバックする", async () => {
    const connection = await renderHydrated();
    await vi.waitFor(() => expect(dockProps[dockProps.length - 1]?.sessionShellActions).toBeTruthy());
    act(() =>
      dockProps[dockProps.length - 1].sessionShellActions!.registerGlossaryTerm({
        term: "API",
        workspaceId: "peer::pc_b::w9",
        projectId: "peer::pc_b::p1",
        sessionId: "peer::pc_b::s9",
      }),
    );
    expect((await screen.findByTestId("settings-modal")).dataset.tab).toBe("glossary");
    expect(settingsProps[settingsProps.length - 1].initialGlossaryRequest).toEqual({ term: "API" });
    await vi.waitFor(() =>
      expect(glossaryStoreFor(connection).getState()).toMatchObject({ workspaceId: "w1", projectId: null, sessionId: null }),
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

  it("略語辞書は設定モーダルの辞書タブへ集約し、辞書ストアの表示要求も同じタブで受け、遠隔認証画面へ移ると閉じる", async () => {
    const connection = await renderHydrated("");
    expect(screen.queryByRole("button", { name: "略語辞書・用語アシスト" })).toBeNull();
    const nav = within(screen.getByRole("navigation", { name: "モバイルナビゲーション" }));
    fireEvent.click(nav.getByRole("button", { name: "その他" }));
    fireEvent.click(nav.getByRole("button", { name: "略語辞書・アシスト" }));
    expect((await screen.findByTestId("settings-modal")).dataset.tab).toBe("glossary");
    const modal = await screen.findByTestId("glossary-modal", {}, { timeout: 3000 });
    expect(modal.getAttribute("data-tab")).toBe("settings");
    fireEvent.click(screen.getByText("settings-close"));

    // 用語ポップオーバー等からの要求（辞書ストア経由）も設定モーダルの辞書タブで開く。
    act(() => glossaryStoreFor(connection).openModal("custom", "LGTM"));
    expect((await screen.findByTestId("glossary-modal")).getAttribute("data-tab")).toBe("custom");
    expect(glossaryStoreFor(connection).getState().modal).toBeNull();

    act(() => FakeWebSocket.latest.serverClose(4401));
    await screen.findByTestId("remote-auth-gate", {}, { timeout: 3000 });
    expect(screen.queryByTestId("glossary-modal")).toBeNull();
    expect(screen.queryByTestId("settings-modal")).toBeNull();
    connection.stop();
  });

  it("設定モーダルの辞書タブは親の再レンダーで表示要求を作り直さず、入力中のフォームを保持する", async () => {
    const connection = await renderHydrated();
    const nav = within(screen.getByRole("navigation", { name: "モバイルナビゲーション" }));
    fireEvent.click(nav.getByRole("button", { name: "その他" }));
    fireEvent.click(nav.getByRole("button", { name: "略語辞書・アシスト" }));
    const draft = (await screen.findByLabelText("glossary-draft", {}, { timeout: 3000 })) as HTMLInputElement;
    fireEvent.change(draft, { target: { value: "入力中" } });
    glossaryRequests.length = 0;

    fireEvent.click(screen.getByRole("button", { name: "サイドバーの表示を切り替え" }));
    fireEvent.click(screen.getByRole("button", { name: "サイドバーの表示を切り替え" }));
    expect(glossaryRequests.length).toBeGreaterThan(0);
    expect(new Set(glossaryRequests).size).toBe(1);
    expect((screen.getByLabelText("glossary-draft") as HTMLInputElement).value).toBe("入力中");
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

  it("言語・テーマ・アプリ情報はトップバーから外し、設定モーダルのテーマ切替を brand.cliName 由来のキーへ保存する", async () => {
    expect(LANGUAGE_STORAGE_KEY).toBe(`${brand.cliName}.language`);
    expect(THEME_STORAGE_KEY).toBe(`${brand.cliName}.theme`);
    const connection = await renderHydrated();
    const topbar = within(document.querySelector<HTMLElement>(".topbar")!);
    expect(topbar.queryByRole("group", { name: "表示言語" })).toBeNull();
    expect(topbar.queryByRole("button", { name: /テーマに切り替え/ })).toBeNull();
    expect(topbar.queryByRole("button", { name: "アプリ情報とライセンス" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "設定を開く" }));
    await screen.findByTestId("settings-modal");
    const props = settingsProps[settingsProps.length - 1];
    act(() => props.onThemeChange?.("light"));
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");
    expect(settingsProps[settingsProps.length - 1].theme).toBe("light");
    act(() => props.onComposerInputModeChange?.("raw"));
    expect(getPromptSettings().composerInputMode).toBe("raw");
    connection.stop();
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
      fireEvent.keyDown(window, { code: "KeyB", key: "b", ctrlKey: true });
      expect(await screen.findByText("Fix login")).toBeTruthy();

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
      // 遅延チャンクはファイル内で 1 度だけ読み込まれる（先行テストで読み込み済みでも 1 回に留まる）。
      expect(lazyLoads.settings).toBeLessThanOrEqual(1);
      fireEvent.click(screen.getByRole("button", { name: "設定を開く" }));
      await screen.findByTestId("settings-modal", {}, { timeout: 3000 });
      fireEvent.click(screen.getByText("settings-close"));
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
      // 通知音の合成処理は初回再生時に動的 import で読み込む。
      await vi.waitFor(() => expect(playSound.mock.calls.map(([kind]) => kind)).toEqual(["complete", "error", "error", "attention"]));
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

      fireEvent.click(screen.getByText("beta-repo", { selector: ".nx-sb-group-name" }));
      await vi.waitFor(() => expect(rightPaneProps[rightPaneProps.length - 1].workspace?.workspace_id).toBe("w2"));
      expect(rightPaneProps.filter((props) => props.workspace?.workspace_id === "w2").map((props) => props.activeSessionId)).not.toContain("s1");
      expect(rightPaneProps[rightPaneProps.length - 1].activeSessionId).toBeNull();
      expect(glossaryStoreFor(connection).getState()).toMatchObject({ workspaceId: "w2", projectId: null, sessionId: null });
      connection.stop();
    });
  });
  describe("RC2 アプリシェル統合", () => {
    const keyDown = (target: Window | Element, init: KeyboardEventInit) => fireEvent.keyDown(target, init);

    it("トップバーは左ゾーン・ドラッグ余白・右ゾーン・ウィンドウ操作の単一行で、右ゾーンにツール群だけを置く", async () => {
      window.__NEXUM_WINDOW__ = {
        minimize: vi.fn(async () => {}),
        toggleMaximize: vi.fn(async () => {}),
        isMaximized: vi.fn(async () => false),
        startDragging: vi.fn(async () => {}),
        requestClose: vi.fn(async () => {}),
        platform: "windows",
        customTitlebar: true,
        onMaximizeChanged: vi.fn(() => () => {}),
      };
      const connection = await renderHydrated();
      const topbar = document.querySelector<HTMLElement>(".topbar")!;
      expect([...topbar.children].map((child) => child.className)).toEqual([
        "topbar-left",
        "topbar-drag-spacer",
        "topbar-actions",
        "window-controls",
      ]);
      const actions = within(topbar.querySelector<HTMLElement>(".topbar-actions")!);
      expect(actions.getAllByRole("button").map((button) => button.getAttribute("aria-label"))).toEqual([
        "ハーネス設定",
        "GitHub",
        "使用量",
        "リソースモニター",
        "設定を開く",
        "右ペインの表示を切り替え",
      ]);
      expect(actions.getByRole("status").textContent).toContain("接続済み");

      // 中央の余白はドラッグ・ダブルクリック最大化を受ける。
      const spacer = topbar.querySelector<HTMLElement>(".topbar-drag-spacer")!;
      fireEvent.mouseDown(spacer, { button: 0, detail: 1 });
      fireEvent.mouseDown(spacer, { button: 0, detail: 2 });
      expect(window.__NEXUM_WINDOW__.startDragging).toHaveBeenCalledTimes(1);
      expect(window.__NEXUM_WINDOW__.toggleMaximize).toHaveBeenCalledTimes(1);
      connection.stop();
    });

    it("空白領域・ヘッダ・ボタンでは標準の右クリックメニューを抑止し、入力欄と子の独自メニューは妨げない", async () => {
      const connection = await renderHydrated();
      expect(fireEvent.contextMenu(document.querySelector(".topbar")!)).toBe(false);
      expect(fireEvent.contextMenu(screen.getByRole("button", { name: "設定を開く" }))).toBe(false);
      expect(fireEvent.contextMenu(screen.getByTestId("dock"))).toBe(false);
      expect(fireEvent.contextMenu(screen.getByLabelText("dock-state"))).toBe(true);
      expect(fireEvent.contextMenu(screen.getByLabelText("composer-input"))).toBe(true);
      // サイドバーのセッション行は独自メニューを出すため、選択テキスト用メニューは重ねない。
      fireEvent.contextMenu(screen.getByText("Fix login"), { clientX: 5, clientY: 5 });
      await screen.findByRole("menuitem", { name: "名前を変更" });
      expect(screen.queryByRole("menuitem", { name: "コピー" })).toBeNull();
      connection.stop();
    });

    it("タイムラインの選択テキストを右クリックするとコピーと辞書登録を出し、登録で設定モーダルの辞書タブを開く", async () => {
      Object.defineProperty(Range.prototype, "getBoundingClientRect", {
        configurable: true,
        value: () => new DOMRect(10, 10, 40, 16),
      });
      try {
        const connection = await renderHydrated();
        const select = (element: HTMLElement) => {
          const range = document.createRange();
          range.selectNodeContents(element);
          const selection = window.getSelection()!;
          selection.removeAllRanges();
          selection.addRange(range);
        };

        select(screen.getByTestId("timeline-long"));
        expect(fireEvent.contextMenu(screen.getByTestId("timeline-long"), { clientX: 20, clientY: 20 })).toBe(false);
        expect(await screen.findByRole("menuitem", { name: "コピー" })).toBeTruthy();
        // 32 コードポイントを超える選択は辞書登録の対象にしない。
        expect(screen.queryByRole("menuitem", { name: /辞書に登録/ })).toBeNull();
        fireEvent.keyDown(document.activeElement ?? window, { key: "Escape" });
        await vi.waitFor(() => expect(screen.queryByRole("menuitem", { name: "コピー" })).toBeNull());

        select(screen.getByTestId("timeline-text"));
        fireEvent.contextMenu(screen.getByTestId("timeline-text"), { clientX: 20, clientY: 20 });
        fireEvent.click(await screen.findByRole("menuitem", { name: "「API」を辞書に登録…" }));
        expect((await screen.findByTestId("settings-modal")).dataset.tab).toBe("glossary");
        expect(settingsProps[settingsProps.length - 1].initialGlossaryRequest).toMatchObject({
          term: "API",
          workspaceId: "w1",
          sessionId: "s1",
        });
        expect((await screen.findByTestId("glossary-modal")).getAttribute("data-tab")).toBe("custom");
        expect(glossaryStoreFor(connection).getState()).toMatchObject({ workspaceId: "w1", sessionId: "s1" });
        window.getSelection()?.removeAllRanges();
        connection.stop();
      } finally {
        delete (Range.prototype as { getBoundingClientRect?: unknown }).getBoundingClientRect;
      }
    });

    it("keybindStore の割当てで再読込・分割・モーダル・新規セッション・検索・入力モードを一元的に実行する", async () => {
      dockHandle.splitActivePane.mockClear();
      dockHandle.closeActivePane.mockClear();
      const connection = await renderHydrated();
      const reconnect = vi.spyOn(connection, "reconnect").mockImplementation(() => {});

      // Mod+R は状態を再同期し、Shift+Mod+R（リソースモニター）とは衝突しない。
      expect(keyDown(window, { key: "r", code: "KeyR", ctrlKey: true })).toBe(false);
      expect(reconnect).toHaveBeenCalledTimes(1);
      keyDown(window, { key: "R", code: "KeyR", ctrlKey: true, shiftKey: true });
      fireEvent.click(await screen.findByTestId("resource-monitor"));
      expect(reconnect).toHaveBeenCalledTimes(1);

      keyDown(window, { key: "\\", code: "Backslash", ctrlKey: true });
      keyDown(window, { key: "|", code: "Backslash", ctrlKey: true, shiftKey: true });
      expect(dockHandle.splitActivePane.mock.calls).toEqual([["horizontal"], ["vertical"]]);
      // 単一ペインでは閉じる操作を受け付けず、既定動作も妨げない。
      expect(keyDown(window, { key: "w", code: "KeyW", ctrlKey: true })).toBe(true);
      expect(dockHandle.closeActivePane).not.toHaveBeenCalled();

      for (const [code, testId] of [
        ["KeyH", "harness-modal"],
        ["KeyU", "usage-modal"],
        ["KeyG", "github-modal"],
        ["KeyL", "remote-tools-modal"],
      ]) {
        keyDown(window, { key: code.slice(3), code, ctrlKey: true, shiftKey: true });
        fireEvent.click(await screen.findByTestId(testId));
        expect(screen.queryByTestId(testId)).toBeNull();
      }
      keyDown(window, { key: ",", code: "Comma", ctrlKey: true });
      await screen.findByTestId("settings-modal");
      fireEvent.click(screen.getByText("settings-close"));

      keyDown(window, { key: "n", code: "KeyN", ctrlKey: true });
      await screen.findByTestId("session-create");
      expect(sessionCreateProps[sessionCreateProps.length - 1]).toMatchObject({ initialWorkspaceId: "w1" });

      keyDown(window, { key: "k", code: "KeyK", ctrlKey: true });
      await vi.waitFor(() =>
        expect(document.activeElement).toBe(document.querySelector(".sidebar .nx-sb-header input[type='search']")),
      );

      // 入力モード切替はコンポーザ内だけで効き、IME 変換中は無視する。
      expect(getPromptSettings().composerInputMode).toBe("markdown_live");
      keyDown(window, { key: "M", code: "KeyM", ctrlKey: true, shiftKey: true });
      expect(getPromptSettings().composerInputMode).toBe("markdown_live");
      const composer = screen.getByLabelText("composer-input");
      keyDown(composer, { key: "M", code: "KeyM", ctrlKey: true, shiftKey: true, isComposing: true });
      expect(getPromptSettings().composerInputMode).toBe("markdown_live");
      keyDown(composer, { key: "M", code: "KeyM", ctrlKey: true, shiftKey: true });
      expect(getPromptSettings().composerInputMode).toBe("raw");

      // 入力欄内では単キー・非入力スコープの操作（Alt+数字・Mod+B）を発火させない。
      keyDown(composer, { key: "2", code: "Digit2", altKey: true });
      expect(screen.queryByTestId("canvas")).toBeNull();
      connection.stop();
    });

    it("2 ペイン以上の Dock では Mod+W でアクティブペインを閉じる", async () => {
      dockHandle.multi = true;
      dockHandle.closeActivePane.mockClear();
      const connection = await renderHydrated();
      expect(keyDown(window, { key: "w", code: "KeyW", ctrlKey: true })).toBe(false);
      expect(dockHandle.closeActivePane).toHaveBeenCalledTimes(1);
      connection.stop();
    });

    it("モーダル表示中は Mod+W・Alt+数字のワークベンチ操作を背後で発火しない", async () => {
      dockHandle.multi = true;
      dockHandle.closeActivePane.mockClear();
      const connection = await renderHydrated();
      const modal = document.createElement("div");
      modal.setAttribute("aria-modal", "true");
      document.body.append(modal);
      expect(keyDown(window, { key: "w", code: "KeyW", ctrlKey: true })).toBe(true);
      keyDown(window, { key: "2", code: "Digit2", altKey: true });
      expect(dockHandle.closeActivePane).not.toHaveBeenCalled();
      expect(screen.queryByTestId("canvas")).toBeNull();

      modal.remove();
      expect(keyDown(window, { key: "w", code: "KeyW", ctrlKey: true })).toBe(false);
      expect(dockHandle.closeActivePane).toHaveBeenCalledTimes(1);
      connection.stop();
    });

    it("使用量・GitHub・Canvas・セッション本文の参照をセッション遷移・統合ブラウザー・ファイルビューアへ結線する", async () => {
      const connection = await renderHydrated();
      fireEvent.click(screen.getByText("Fix login"));
      fireEvent.click(screen.getByRole("button", { name: "使用量" }));
      await screen.findByTestId("usage-modal");
      const usage = modalProps["usage-modal"] as {
        workspace: { workspace_id: string } | null;
        activeSessionId: string | null;
        contextUsedTokens?: unknown;
      };
      expect(usage.workspace?.workspace_id).toBe("w1");
      expect(usage.activeSessionId).toBe("s1");
      expect(usage.contextUsedTokens).toBeUndefined();
      fireEvent.click(screen.getByTestId("usage-modal"));

      fireEvent.click(screen.getByRole("button", { name: "GitHub" }));
      await screen.findByTestId("github-modal");
      const github = modalProps["github-modal"] as { initialWorkspaceId: string; onOpenUrl: (url: string) => void };
      expect(github.initialWorkspaceId).toBe("w1");
      act(() => github.onOpenUrl("https://example.com/issues/1"));
      await screen.findByTestId("integrated-browser");
      expect(screen.queryByTestId("github-modal")).toBeNull();
      expect(modalProps["integrated-browser"].source).toEqual({ kind: "url", url: "https://example.com/issues/1" });
      fireEvent.click(screen.getByTestId("integrated-browser"));

      const shell = dockProps[dockProps.length - 1].sessionShellActions!;
      const scope = { workspaceId: "w1", sessionId: "s1", workspaceRoot: "/work/alpha" };
      act(() => shell.openFile({ path: "src/main.rs", startLine: 3 }, scope));
      await screen.findByTestId("file-viewer");
      expect(modalProps["file-viewer"]).toMatchObject({
        workspaceId: "w1",
        sessionId: "s1",
        workspaceRoot: "/work/alpha",
        initialTarget: { path: "src/main.rs", startLine: 3 },
      });
      act(() => (modalProps["file-viewer"].onOpenHtmlInBrowser as (target: { path: string }) => void)({ path: "/work/alpha/index.html" }));
      await screen.findByTestId("integrated-browser");
      expect(modalProps["integrated-browser"].source).toEqual({
        kind: "local_html",
        workspaceId: "w1",
        sessionId: "s1",
        path: "/work/alpha/index.html",
      });

      fireEvent.click(within(screen.getByRole("group", { name: "表示ビュー" })).getByRole("button", { name: /Canvas/ }));
      await screen.findByTestId("canvas");
      const canvas = canvasProps[canvasProps.length - 1];
      expect(canvas.activeSessionId).toBe("s1");
      act(() => canvas.onOpenSession?.("w1", "s1"));
      expect(screen.queryByTestId("canvas")).toBeNull();
      connection.stop();
    });

    it("ファイルビューア・統合ブラウザーを openViewsStore で最小化・右ペイン復帰・横断切替し、遠隔認証画面では全ビューを閉じる", async () => {
      const connection = await renderHydrated("");
      expect(screen.queryByTestId("right-pane")).toBeNull();
      const shell = dockProps[dockProps.length - 1].sessionShellActions!;
      const scope = { workspaceId: "w1", sessionId: "s1", workspaceRoot: "/work/alpha" };
      act(() => shell.openFile({ path: "src/main.rs", startLine: 3 }, scope));
      await screen.findByTestId("file-viewer");
      const fileViewId = getOpenViewsState().activeViewId!;
      const fileProps = () => modalProps["file-viewer"] as { onMinimize: () => void; openViews: OpenViewsSidebarProps };
      expect(fileProps().openViews.views.map((view) => view.id)).toEqual([fileViewId]);

      act(() => fileProps().onMinimize());
      expect(screen.queryByTestId("file-viewer")).toBeNull();
      expect(await screen.findByTestId("right-pane")).toBeTruthy();
      expect(screen.getByRole("status", { name: "最小化中のビュー (1)" }).textContent).toBe("1");

      act(() => activateView(fileViewId));
      await screen.findByTestId("file-viewer");
      expect(screen.queryByRole("status", { name: /最小化中のビュー/ })).toBeNull();

      act(() => fileProps().openViews.onNewBrowser!());
      await screen.findByTestId("integrated-browser");
      expect(screen.queryByTestId("file-viewer")).toBeNull();
      const browserProps = () =>
        modalProps["integrated-browser"] as {
          source: unknown;
          onUrlChange: (url: string) => void;
          openViews: OpenViewsSidebarProps;
        };
      expect(browserProps().source).toEqual({ kind: "url", url: "https://github.com" });
      act(() => browserProps().onUrlChange("https://github.com/nexum/issues"));
      expect(browserProps().source).toEqual({ kind: "url", url: "https://github.com/nexum/issues" });
      expect(browserProps().openViews.views.map((view) => view.kind)).toEqual(["file", "browser"]);

      act(() => browserProps().openViews.onActivate(fileViewId));
      await screen.findByTestId("file-viewer");
      expect(screen.queryByTestId("integrated-browser")).toBeNull();

      act(() => FakeWebSocket.latest.serverClose(4401));
      const gate = await screen.findByTestId("remote-auth-gate");
      expect(gate.dataset.revoked).toBe("true");
      expect(getOpenViewsState()).toEqual<OpenViewsState>({ views: [], activeViewId: null, minimized: false });
      expect(screen.queryByTestId("file-viewer")).toBeNull();
      expect(document.body.textContent).not.toContain("device_revoked");
      connection.stop();
    });

    it("Dock のペイン配置の変化をサイドバーの選択中・分割表示中セッションへ同期する", async () => {
      const second = { ...(rpcResults["session.list"] as { sessions: SessionSummary[] }).sessions[0], session_id: "s2", title: "Add tests" };
      const connection = await renderHydrated();
      act(() => FakeWebSocket.latest.emit({ seq_id: 4, timestamp_ms: 2, event: { type: "session_updated", session: second } }));
      const row = async (title: string) => (await screen.findByText(title)).closest<HTMLElement>(".nx-sb-session")!;
      act(() => dockProps[dockProps.length - 1].onLayoutSessionsChange!({ activeSessionId: "s2", openSessionIds: ["s1", "s2"] }));
      await vi.waitFor(async () => expect((await row("Add tests")).getAttribute("aria-current")).toBe("true"));
      expect((await row("Fix login")).dataset.splitOpen).toBe("true");
      expect((await row("Fix login")).getAttribute("aria-current")).toBeNull();

      act(() => dockProps[dockProps.length - 1].onLayoutSessionsChange!({ activeSessionId: "s1", openSessionIds: ["s1"] }));
      await vi.waitFor(async () => expect((await row("Fix login")).getAttribute("aria-current")).toBe("true"));
      expect((await row("Add tests")).dataset.splitOpen).toBeUndefined();
      connection.stop();
    });

    it("終了確認・設定モーダルが開くと前面の統合ブラウザーを一時アンマウントし、閉じると元URLで復帰する", async () => {
      let requestClose = () => {};
      window.__NEXUM_CLOSE__ = {
        getBehavior: vi.fn(async () => ({ behavior: "ask" as DesktopCloseBehavior })),
        setBehavior: vi.fn(async (behavior: DesktopCloseBehavior) => ({ behavior })),
        executeAction: vi.fn(async () => {}),
        onCloseRequested: vi.fn((cb: () => void) => {
          requestClose = cb;
          return () => {};
        }),
      };
      try {
        const connection = await renderHydrated();
        const shell = dockProps[dockProps.length - 1].sessionShellActions!;
        act(() => shell.openUrl("https://example.com/docs"));
        await screen.findByTestId("integrated-browser");

        // 設定モーダル表示中は統合ブラウザーがアンマウントされ Z オーダー衝突を防ぎ、閉じると復帰する。
        fireEvent.click(screen.getByRole("button", { name: "設定を開く" }));
        await screen.findByTestId("settings-modal");
        expect(screen.queryByTestId("integrated-browser")).toBeNull();
        fireEvent.click(screen.getByText("settings-close"));
        await screen.findByTestId("integrated-browser");

        // OS の終了確認要求でも統合ブラウザーが退避し、キャンセルで復帰する。
        act(() => requestClose());
        const closeBtn = await screen.findByTestId("close-confirm");
        expect(screen.queryByTestId("integrated-browser")).toBeNull();
        fireEvent.click(closeBtn);
        await screen.findByTestId("integrated-browser");

        connection.stop();
      } finally {
        delete window.__NEXUM_CLOSE__;
      }
    });

    it("サイドバーの Scratch 作成ボタンからワークスペースなしで SessionCreateModal を開き、作成後に Dock で開く", async () => {
      const scratchWorkspace = {
        workspace_id: "ws_scratch",
        name: "Scratch",
        root_path: "/tmp/nexum-scratch",
        is_git_repo: false,
        is_scratch: true,
        sort_order: 1,
        is_collapsed: false,
        created_at_ms: 2,
        updated_at_ms: 2,
      };
      const scratchSession: SessionSummary = {
        session_id: "s_scratch",
        workspace_id: "ws_scratch",
        driver_id: "mock",
        title: "Scratch note",
        status: "idle",
        target: { kind: "local", working_dir: "/tmp/nexum-scratch" },
        sort_order: 0,
        project_sort_order: 0,
        created_at_ms: 2,
        updated_at_ms: 2,
      };
      const connection = await renderHydrated();
      const sidebar = screen.getByRole("complementary");
      fireEvent.click(within(sidebar).getByRole("button", { name: "ワークスペースなしで新規セッション" }));
      await screen.findByTestId("session-create");
      const modal = sessionCreateProps[sessionCreateProps.length - 1] as {
        initialWorkspaceId: string | null;
        onCreated: (session: SessionSummary) => void;
      };
      expect(modal.initialWorkspaceId).toBeNull();

      act(() => {
        FakeWebSocket.latest.emit({
          seq_id: 4,
          timestamp_ms: 2,
          event: { type: "workspace_updated", workspace: scratchWorkspace },
        });
        FakeWebSocket.latest.emit({
          seq_id: 5,
          timestamp_ms: 3,
          event: { type: "session_updated", session: scratchSession },
        });
        modal.onCreated(scratchSession);
      });
      await vi.waitFor(() => {
        const latestDock = dockProps[dockProps.length - 1];
        expect(latestDock.workspaceId).toBe("ws_scratch");
        expect(latestDock.openRequest?.ref).toEqual({ kind: "session", sessionId: "s_scratch" });
      });
      expect(screen.queryByTestId("session-create")).toBeNull();
      connection.stop();
    });

    it("ワークスペース 0 件時および Scratch ワークスペース表示時でも session.new キーバインドで Scratch 作成モーダルを開ける", async () => {
      // 1) ワークスペース 0 件時: 空状態ボタンと Ctrl+N の両方で initialWorkspaceId: null を渡す。
      const emptyConnection = await renderHydrated("t", {}, { "workspace.list": { workspaces: [] }, "session.list": { sessions: [] } });
      const placeholder = screen.getByText("ワークスペースを追加してください").closest(".panel-placeholder") as HTMLElement;
      fireEvent.click(within(placeholder).getByRole("button", { name: "ワークスペースなしで新規セッション" }));
      await screen.findByTestId("session-create");
      expect(sessionCreateProps[sessionCreateProps.length - 1]).toMatchObject({ initialWorkspaceId: null });
      act(() => (sessionCreateProps[sessionCreateProps.length - 1].onClose as () => void)());
      expect(screen.queryByTestId("session-create")).toBeNull();

      keyDown(window, { key: "n", code: "KeyN", ctrlKey: true });
      await screen.findByTestId("session-create");
      expect(sessionCreateProps[sessionCreateProps.length - 1]).toMatchObject({ initialWorkspaceId: null });
      emptyConnection.stop();
      cleanup();

      // 2) Scratch ワークスペースがアクティブのときも Ctrl+N で initialWorkspaceId: null を渡す。
      const scratchConnection = await renderHydrated(
        "t",
        {},
        {
          "workspace.list": {
            workspaces: [
              {
                workspace_id: "ws_scratch",
                name: "Scratch",
                root_path: "/tmp/nexum-scratch",
                is_git_repo: false,
                is_scratch: true,
                created_at_ms: 1,
                updated_at_ms: 1,
              },
            ],
          },
          "session.list": {
            sessions: [
              {
                session_id: "s_scratch",
                workspace_id: "ws_scratch",
                driver_id: "mock",
                title: "Fix login",
                status: "idle",
                target: { kind: "local", working_dir: "/tmp/nexum-scratch" },
                created_at_ms: 1,
                updated_at_ms: 1,
              },
            ],
          },
        },
      );
      keyDown(window, { key: "n", code: "KeyN", ctrlKey: true });
      await screen.findByTestId("session-create");
      expect(sessionCreateProps[sessionCreateProps.length - 1]).toMatchObject({ initialWorkspaceId: null });
      scratchConnection.stop();
    });

    it("App マウント時と appearanceStore 更新時にカード不透明度 CSS 変数を documentElement へ同期する", async () => {
      document.documentElement.style.removeProperty("--nx-prompt-card-opacity");
      document.documentElement.style.removeProperty("--nx-assistant-card-opacity");
      const connection = await renderHydrated();
      expect(document.documentElement.style.getPropertyValue("--nx-prompt-card-opacity")).toBe("1");
      expect(document.documentElement.style.getPropertyValue("--nx-assistant-card-opacity")).toBe("1");

      act(() => {
        setPromptCardOpacity(0.65);
        setAssistantCardOpacity(0.8);
      });
      await vi.waitFor(() => {
        expect(document.documentElement.style.getPropertyValue("--nx-prompt-card-opacity")).toBe("0.65");
        expect(document.documentElement.style.getPropertyValue("--nx-assistant-card-opacity")).toBe("0.8");
      });
      connection.stop();
    });
  });

  describe("v1.6 PC グループ・プロバイダー接続の配線", () => {
    const peerWorkspace = {
      workspace_id: "peer::pc_b::w5",
      name: "remote-repo",
      root_path: "/srv/remote",
      is_git_repo: true,
      created_at_ms: 1,
      updated_at_ms: 1,
    };
    const peerSession: SessionSummary = {
      ...(rpcResults["session.list"] as { sessions: SessionSummary[] }).sessions[0],
      session_id: "peer::pc_b::s7",
      workspace_id: "peer::pc_b::w5",
      title: "Remote refactor",
    };
    const peerStatus = {
      local_peer: { peer_id: "pc_a", display_name: "PC_A", detected_lan_urls: [], lan_listener_active: false },
      group: { group_id: "g1", name: "home", role: "owner", coordinator_url: "https://example.invalid", lan_enabled: false, created_at_ms: 1, updated_at_ms: 1 },
      members: [
        { peer_id: "pc_b", display_name: "Desk PC", role: "member", is_self: false, status: "online", workspace_count: 1, session_count: 1, drivers: [] },
      ],
      peer_workspaces: [{ peer_id: "pc_b", peer_name: "Desk PC", workspace: peerWorkspace }],
      peer_sessions: [{ peer_id: "pc_b", peer_name: "Desk PC", session: peerSession }],
      peer_attentions: [],
    };
    const lastSessionCreate = () => sessionCreateProps[sessionCreateProps.length - 1] as { onOpenProviderSettings: () => void };

    it("サイドバーの PC グループ管理・PC 指定の新規セッションを設定タブと作成モーダルへ配線する", async () => {
      const connection = await renderHydrated("t", {}, { "peer_group.status": peerStatus });
      fireEvent.click(await screen.findByRole("button", { name: "PC グループを管理" }));
      expect((await screen.findByTestId("settings-modal")).dataset.tab).toBe("peerGroup");
      fireEvent.click(screen.getByText("settings-close"));

      fireEvent.click(screen.getByRole("button", { name: "この PC で新規セッション" }));
      await screen.findByTestId("session-create");
      expect(sessionCreateProps[sessionCreateProps.length - 1]).toMatchObject({ targetPeerId: "pc_b", initialWorkspaceId: undefined });

      act(() => lastSessionCreate().onOpenProviderSettings());
      expect(screen.queryByTestId("session-create")).toBeNull();
      expect((await screen.findByTestId("settings-modal")).dataset.tab).toBe("providers");
      connection.stop();
    });

    it("セッションパネルのプロバイダー設定導線で設定モーダルのプロバイダータブを開く", async () => {
      const connection = await renderHydrated();
      await screen.findByTestId("dock");
      act(() => dockProps[dockProps.length - 1].sessionShellActions?.openProviderSettings?.());
      expect((await screen.findByTestId("settings-modal")).dataset.tab).toBe("providers");
      connection.stop();
    });

    it("接続先 PC のセッションは表示中の Dock に開き、右ペインへピアのワークスペースとセッションを渡す", async () => {
      const connection = await renderHydrated("t", {}, { "peer_group.status": peerStatus });
      fireEvent.click(await screen.findByText("Remote refactor"));
      await vi.waitFor(() =>
        expect(dockProps[dockProps.length - 1]).toMatchObject({
          workspaceId: "w1",
          openRequest: { workspaceId: "peer::pc_b::w5", ref: { kind: "session", sessionId: "peer::pc_b::s7" } },
        }),
      );
      act(() =>
        dockProps[dockProps.length - 1].onLayoutSessionsChange?.({ activeSessionId: "peer::pc_b::s7", openSessionIds: ["peer::pc_b::s7"] }),
      );
      rightPaneProps.length = 0;
      fireEvent.click(screen.getByRole("button", { name: "右ペインの表示を切り替え" }));
      await screen.findByTestId("right-pane");
      const props = rightPaneProps[rightPaneProps.length - 1];
      expect(props.workspace?.workspace_id).toBe("peer::pc_b::w5");
      expect(props.peerName).toBe("Desk PC");
      expect(props.activeSessionId).toBe("peer::pc_b::s7");
      expect(props.sessions.map((session) => session.session_id)).toEqual(["peer::pc_b::s7"]);
      expect(props.workflowRuns).toEqual([]);

      // ピアのワークスペースを指す新規セッション要求は、その PC 上での作成として開く。
      act(() => props.actions.requestNewSession({ workspaceId: "peer::pc_b::w5", worktreePath: "/srv/remote" }));
      await screen.findByTestId("session-create");
      expect(sessionCreateProps[sessionCreateProps.length - 1]).toMatchObject({
        initialWorkspaceId: "peer::pc_b::w5",
        targetPeerId: "pc_b",
      });
      connection.stop();
    });

    it("自端末のワークスペースが無くても接続先 PC のセッションをピアのワークスペースの Dock で開く", async () => {
      const connection = await renderHydrated("t", {}, { "workspace.list": { workspaces: [] }, "peer_group.status": peerStatus });
      expect(screen.queryByTestId("dock")).toBeNull();
      fireEvent.click(await screen.findByText("Remote refactor"));
      await vi.waitFor(() =>
        expect(dockProps[dockProps.length - 1]).toMatchObject({
          workspaceId: "peer::pc_b::w5",
          openRequest: { ref: { kind: "session", sessionId: "peer::pc_b::s7" } },
        }),
      );
      connection.stop();
    });

    const snapshot = (seqId: number, workspaces: PeerWorkspaceRecord[], sessions: PeerSessionRecord[]) =>
      act(() =>
        FakeWebSocket.latest.emit({
          seq_id: seqId,
          timestamp_ms: seqId,
          event: { type: "peer_snapshot_synced", peer_id: "pc_b", peer_name: "Desk PC", workspaces, sessions, drivers: [], attentions: [] },
        }),
      );

    it("自端末のワークスペースが無いまま接続先 PC のワークスペースが失効したら、開いたセッションが無ければピアの Dock を外す", async () => {
      const connection = await renderHydrated("t", {}, { "workspace.list": { workspaces: [] }, "peer_group.status": peerStatus });
      fireEvent.click(await screen.findByText("Remote refactor"));
      await vi.waitFor(() => expect(dockProps[dockProps.length - 1]?.workspaceId).toBe("peer::pc_b::w5"));
      act(() =>
        dockProps[dockProps.length - 1].onLayoutSessionsChange?.({ activeSessionId: "peer::pc_b::s7", openSessionIds: ["peer::pc_b::s7"] }),
      );
      snapshot(4, [], [{ peer_id: "pc_b", peer_name: "Desk PC", session: peerSession }]);
      // 開いたままのセッションがある間は Dock を保つ。
      expect(screen.getByTestId("dock")).toBeTruthy();
      act(() => dockProps[dockProps.length - 1].onLayoutSessionsChange?.({ activeSessionId: null, openSessionIds: [] }));
      await vi.waitFor(() => expect(screen.queryByTestId("dock")).toBeNull());
      connection.stop();
    });

    it("ピアの記録が消えてもスコープ付きワークスペースでは右ペインが自端末のワークフロー一覧を取りに行かない", async () => {
      const connection = await renderHydrated("t", {}, { "peer_group.status": peerStatus });
      fireEvent.click(await screen.findByText("Remote refactor"));
      act(() =>
        dockProps[dockProps.length - 1].onLayoutSessionsChange?.({ activeSessionId: "peer::pc_b::s7", openSessionIds: ["peer::pc_b::s7"] }),
      );
      snapshot(4, [], [{ peer_id: "pc_b", peer_name: "Desk PC", session: peerSession }]);
      rightPaneProps.length = 0;
      fireEvent.click(screen.getByRole("button", { name: "右ペインの表示を切り替え" }));
      await screen.findByTestId("right-pane");
      expect(rightPaneProps[rightPaneProps.length - 1].activeSessionId).toBe("peer::pc_b::s7");
      await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
      const workflowLists = vi
        .mocked(fetch)
        .mock.calls.map(([, init]) => JSON.parse(String(init?.body ?? "{}")) as { method?: string; params?: { workspace_id?: string } })
        .filter((body) => body.method === "workflow.list");
      expect(workflowLists.map((body) => body.params?.workspace_id)).not.toContain("peer::pc_b::w5");
      connection.stop();
    });

    it("接続先 PC のセッション選択中も使用量モーダルと Canvas へはピアのセッション ID を渡さない", async () => {
      const connection = await renderHydrated("t", {}, { "peer_group.status": peerStatus });
      fireEvent.click(await screen.findByText("Remote refactor"));
      act(() =>
        dockProps[dockProps.length - 1].onLayoutSessionsChange?.({ activeSessionId: "peer::pc_b::s7", openSessionIds: ["peer::pc_b::s7"] }),
      );
      fireEvent.click(screen.getByRole("button", { name: "使用量" }));
      await screen.findByTestId("usage-modal");
      expect((modalProps["usage-modal"] as { activeSessionId: string | null }).activeSessionId).toBeNull();
      fireEvent.click(screen.getByTestId("usage-modal"));

      fireEvent.click(within(screen.getByRole("group", { name: "表示ビュー" })).getByRole("button", { name: /Canvas/ }));
      await screen.findByTestId("canvas");
      expect(canvasProps[canvasProps.length - 1].activeSessionId).toBeNull();
      connection.stop();
    });
  });
});
