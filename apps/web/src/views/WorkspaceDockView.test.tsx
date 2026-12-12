import type { WorkspaceRecord } from "@nexum/rpc-types";
import { act, cleanup, render, screen } from "@testing-library/react";
import { useEffect } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import type { DockOpenRequest } from "./dockTypes";
import WorkspaceDockView from "./WorkspaceDockView";

class FakeDockApi {
  static latest: FakeDockApi;
  panels = new Map<string, { api: { setActive: () => void } }>();
  layoutListeners = new Set<() => void>();
  fromJSON = vi.fn((_layout: unknown) => {});
  clear = vi.fn();
  toJSON = vi.fn((): unknown => ({ grid: "ok" }));
  addPanel = vi.fn((options: { id: string }) => {
    this.panels.set(options.id, { api: { setActive: vi.fn() } });
  });

  constructor() {
    FakeDockApi.latest = this;
  }

  getPanel(id: string) {
    return this.panels.get(id);
  }

  onDidLayoutChange(listener: () => void) {
    this.layoutListeners.add(listener);
    return { dispose: () => this.layoutListeners.delete(listener) };
  }

  changeLayout() {
    for (const listener of this.layoutListeners) listener();
  }
}

vi.mock("dockview-react", () => ({
  themeDark: {},
  DockviewReact: ({ onReady }: { onReady: (event: { api: FakeDockApi }) => void }) => {
    useEffect(() => onReady({ api: new FakeDockApi() }), []);
    return <div data-testid="dockview" />;
  },
}));

const workspace = (id: string, layout?: string): WorkspaceRecord => ({
  workspace_id: id,
  name: id,
  root_path: `/work/${id}`,
  is_git_repo: false,
  created_at_ms: 1,
  updated_at_ms: 1,
  ...(layout ? { dock_layout_json: layout } : {}),
});

async function setup(layout?: string) {
  const calls: { method: string; params: unknown }[] = [];
  const rpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    switch (method) {
      case "workspace.list":
        return { workspaces: [workspace("w1", layout), workspace("w2")] };
      case "driver.list":
        return { drivers: [] };
      case "session.list":
        return { sessions: [] };
      case "pty.list":
        return { ptys: [] };
      default:
        return {};
    }
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "0.2", current_seq_id: 1 } });
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  const value = { store, connection: {} as DaemonConnection };
  const dock = (openRequest: DockOpenRequest | null, onOpenHandled: (nonce: number) => void) => (
    <CoreProvider value={value}>
      <WorkspaceDockView workspaceId="w1" openRequest={openRequest} onOpenHandled={onOpenHandled} />
    </CoreProvider>
  );
  const renderDock = (openRequest: DockOpenRequest | null, onOpenHandled = vi.fn()) => {
    const view = render(dock(openRequest, onOpenHandled));
    return { ...view, request: (next: DockOpenRequest) => view.rerender(dock(next, onOpenHandled)) };
  };
  return { store, calls, renderDock };
}

describe("WorkspaceDockView", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("破損したレイアウト JSON は空レイアウトで開き、復元失敗を通知する", async () => {
    const { renderDock } = await setup("{broken");
    renderDock(null);
    expect(FakeDockApi.latest.clear).toHaveBeenCalled();
    expect(screen.getByRole("alert").textContent).toMatch(/.+/);
  });

  it("別ワークスペース宛ての openRequest は開かず消費もしない", async () => {
    const { renderDock } = await setup();
    const handled = vi.fn();
    const view = renderDock({ workspaceId: "w2", ref: { kind: "session", sessionId: "s1" }, nonce: 1 }, handled);
    expect(FakeDockApi.latest.addPanel).not.toHaveBeenCalled();
    expect(handled).not.toHaveBeenCalled();

    view.request({ workspaceId: "w1", ref: { kind: "session", sessionId: "s1" }, nonce: 2 });
    expect(FakeDockApi.latest.addPanel).toHaveBeenCalledWith(expect.objectContaining({ id: "session:s1" }));
    expect(handled).toHaveBeenCalledWith(2);
  });

  it("アンマウント時の保存は削除済みワークスペースへ送らず、toJSON の例外でも落ちない", async () => {
    const { store, calls, renderDock } = await setup();
    vi.useFakeTimers();
    const view = renderDock(null);
    const api = FakeDockApi.latest;

    api.toJSON.mockImplementationOnce(() => {
      throw new Error("serialize");
    });
    api.changeLayout();
    expect(() => vi.advanceTimersByTime(500)).not.toThrow();
    expect(calls.some((c) => c.method === "workspace.update_layout")).toBe(false);

    api.changeLayout();
    store.onEnvelope({ seq_id: 2, timestamp_ms: 2, event: { type: "workspace_deleted", workspace_id: "w1" } });
    view.unmount();
    expect(calls.some((c) => c.method === "workspace.update_layout")).toBe(false);
  });

  it("デバウンス後にレイアウトを保存する", async () => {
    const { store, calls, renderDock } = await setup();
    vi.useFakeTimers();
    renderDock(null);
    FakeDockApi.latest.changeLayout();
    vi.advanceTimersByTime(500);
    expect(calls.filter((c) => c.method === "workspace.update_layout")).toHaveLength(1);
    expect(store.getState().workspaces.w1.dock_layout_json).toBe('{"grid":"ok"}');
  });
});
