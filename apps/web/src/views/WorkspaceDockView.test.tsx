import type { SessionSummary, WorkspaceRecord } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { createRef, useEffect } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import { registerDockPanelExtension, unregisterDockPanelExtension } from "../extensions";
import "../i18n";
import type { SessionRecoveryShellActions } from "../panels/AgentSessionPanel";
import type { DockOpenRequest, PaneActions } from "./dockTypes";
import WorkspaceDockView, { type WorkspaceDockHandle } from "./WorkspaceDockView";

const lifecycle = vi.hoisted(() => ({ mounts: new Map<string, number>(), unmounts: new Map<string, number>() }));

vi.mock("../panels/AgentSessionPanel", async (importOriginal) => {
  const original = await importOriginal<typeof import("../panels/AgentSessionPanel")>();
  return {
    ...original,
    AgentSessionPanel: ({ sessionId, paneActions }: { sessionId: string; paneActions?: PaneActions }) => {
      useEffect(() => {
        lifecycle.mounts.set(sessionId, (lifecycle.mounts.get(sessionId) ?? 0) + 1);
        return () => void lifecycle.unmounts.set(sessionId, (lifecycle.unmounts.get(sessionId) ?? 0) + 1);
      }, [sessionId]);
      return (
        <section data-session={sessionId}>
          <span>{`session:${sessionId}`}</span>
          {paneActions && <original.PaneActionButtons actions={paneActions} />}
        </section>
      );
    },
  };
});

const workspace = (id: string, layout?: string): WorkspaceRecord => ({
  workspace_id: id,
  name: id,
  root_path: `/work/${id}`,
  is_git_repo: false,
  sort_order: 0,
  is_collapsed: false,
  created_at_ms: 1,
  updated_at_ms: 1,
  ...(layout ? { dock_layout_json: layout } : {}),
});

const sessionSummary = (id: string, workspaceId: string, updatedAtMs: number): SessionSummary => ({
  session_id: id,
  workspace_id: workspaceId,
  driver_id: "mock",
  title: `Chat ${id}`,
  status: "idle",
  target: { kind: "local", working_dir: "/w" },
  sort_order: 0,
  project_sort_order: 0,
  created_at_ms: 1,
  updated_at_ms: updatedAtMs,
});

async function setup(
  layout?: string,
  { w1 = {}, shellActions }: { w1?: Partial<WorkspaceRecord>; shellActions?: SessionRecoveryShellActions } = {},
) {
  const calls: { method: string; params: unknown }[] = [];
  const rpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    switch (method) {
      case "workspace.list":
        return { workspaces: [{ ...workspace("w1", layout), ...w1 }, workspace("w2")] };
      case "driver.list":
        return { drivers: [] };
      case "session.list":
        return { sessions: [sessionSummary("s1", "w1", 1), sessionSummary("s2", "w1", 2), sessionSummary("x9", "w2", 3)] };
      case "pty.list":
        return { ptys: [] };
      case "attention.list":
        return { items: [] };
      case "peer_group.status":
        return {
          local_peer: { peer_id: "pc_a", display_name: "PC_A", detected_lan_urls: [], lan_listener_active: false },
          group: { group_id: "g1", name: "home", role: "owner", coordinator_url: "https://example.invalid", lan_enabled: false, created_at_ms: 1, updated_at_ms: 1 },
          members: [
            { peer_id: "pc_b", display_name: "Desk PC", role: "member", is_self: false, status: "online", workspace_count: 1, session_count: 1, drivers: [] },
          ],
          peer_workspaces: [],
          peer_sessions: [
            { peer_id: "pc_b", peer_name: "Desk PC", session: sessionSummary("peer::pc_b::s9", "peer::pc_b::w9", 4) },
          ],
          peer_attentions: [],
        };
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
  const handle = createRef<WorkspaceDockHandle>();
  const onLayoutSessionsChange = vi.fn();
  const dock = (openRequest: DockOpenRequest | null, onOpenHandled: (nonce: number) => void, workspaceId = "w1") => (
    <CoreProvider value={value}>
      <WorkspaceDockView
        ref={handle}
        workspaceId={workspaceId}
        openRequest={openRequest}
        onOpenHandled={onOpenHandled}
        onOpenInbox={vi.fn()}
        onLayoutSessionsChange={onLayoutSessionsChange}
        sessionShellActions={shellActions}
      />
    </CoreProvider>
  );
  const renderDock = (openRequest: DockOpenRequest | null, onOpenHandled = vi.fn()) => {
    const view = render(dock(openRequest, onOpenHandled));
    return {
      ...view,
      request: (next: DockOpenRequest) => view.rerender(dock(next, onOpenHandled)),
      switchWorkspace: (workspaceId: string) => view.rerender(dock(null, onOpenHandled, workspaceId)),
    };
  };
  return { store, calls, renderDock, handle, onLayoutSessionsChange };
}

const countLeavesOf = (json: string) => (json.match(/"kind":"leaf"/g) ?? []).length;
const panes = () => [...document.querySelectorAll<HTMLElement>(".nx-split-pane")];
const savedLayouts = (calls: { method: string; params: unknown }[]) =>
  calls.filter((c) => c.method === "workspace.update_layout");

function sessionRequest(sessionId: string, nonce: number, mode?: DockOpenRequest["mode"]): DockOpenRequest {
  return { workspaceId: "w1", ref: { kind: "session", sessionId }, nonce, ...(mode ? { mode } : {}) };
}

describe("WorkspaceDockView", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    unregisterDockPanelExtension("notes");
    lifecycle.mounts.clear();
    lifecycle.unmounts.clear();
  });

  it("上部タブを持たず、1 ペインのときはセッションをフルブリードで表示する", async () => {
    const { renderDock } = await setup();
    renderDock(sessionRequest("s1", 1));
    const root = document.querySelector<HTMLElement>("[data-workspace-split-root]")!;
    expect(root.dataset.workspaceSplitRoot).toBe("true");
    expect(screen.queryByRole("tablist")).toBeNull();
    expect(screen.queryByRole("tab")).toBeNull();
    expect(panes()).toHaveLength(1);
    expect(panes()[0].style.width).toBe("100%");
    expect(screen.getByText("session:s1")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "ペインを閉じる" })).toBeNull();
  });

  it("破損したレイアウト JSON は空レイアウトで開き、復元失敗を通知する", async () => {
    const { renderDock } = await setup("{broken");
    renderDock(null);
    expect(screen.getByRole("alert").textContent).toMatch(/.+/);
    expect(screen.getByTestId("dock-empty-clean")).toBeTruthy();
  });

  it("別ワークスペース宛ての openRequest は開かず消費もしない", async () => {
    const { renderDock } = await setup();
    const handled = vi.fn();
    const view = renderDock({ workspaceId: "w2", ref: { kind: "session", sessionId: "s1" }, nonce: 1 }, handled);
    expect(screen.queryByText("session:s1")).toBeNull();
    expect(handled).not.toHaveBeenCalled();

    view.request(sessionRequest("s1", 2));
    expect(screen.getByText("session:s1")).toBeTruthy();
    expect(handled).toHaveBeenCalledWith(2);
  });

  it("ピアセッションは別ワークスペース宛てでも現在の Dock へ開き、ローカルと左右に並べ、消えたら取り除く", async () => {
    const { store, renderDock } = await setup();
    const handled = vi.fn();
    const view = renderDock(sessionRequest("s1", 1), handled);
    view.request({ workspaceId: "peer::pc_b::w9", ref: { kind: "session", sessionId: "peer::pc_b::s9" }, nonce: 2, mode: "split-right" });
    expect(handled).toHaveBeenCalledWith(2);
    expect(panes()).toHaveLength(2);
    expect(screen.getByText("session:s1")).toBeTruthy();
    expect(screen.getByText("session:peer::pc_b::s9")).toBeTruthy();

    act(() =>
      store.onEnvelope({
        seq_id: 2,
        timestamp_ms: 2,
        event: { type: "peer_session_deleted", peer_id: "pc_b", session_id: "peer::pc_b::s9" },
      }),
    );
    expect(panes()).toHaveLength(1);
    expect(screen.queryByText("session:peer::pc_b::s9")).toBeNull();
    expect(screen.getByText("session:s1")).toBeTruthy();
  });

  it("接続先 PC のワークスペース宛ての差分も現在の Dock へ開く", async () => {
    const { renderDock } = await setup();
    const handled = vi.fn();
    const view = renderDock(sessionRequest("s1", 1), handled);
    view.request({ workspaceId: "peer::pc_b::w9", ref: { kind: "diff", workspaceId: "peer::pc_b::w9", worktreePath: "/srv/remote" }, nonce: 2, mode: "split-right" });
    expect(handled).toHaveBeenCalledWith(2);
    expect(panes()).toHaveLength(2);
  });

  it("ワークツリー未指定のピアの差分パネルはピアのワークスペースのルート名を題名にする", async () => {
    const { store, renderDock } = await setup();
    act(() =>
      store.onEnvelope({
        seq_id: 2,
        timestamp_ms: 2,
        event: {
          type: "peer_snapshot_synced",
          peer_id: "pc_b",
          peer_name: "Desk PC",
          workspaces: [{ peer_id: "pc_b", peer_name: "Desk PC", workspace: { ...workspace("peer::pc_b::w9"), root_path: "/srv/remote-repo" } }],
          sessions: [],
          drivers: [],
          attentions: [],
        },
      }),
    );
    const view = renderDock(sessionRequest("s1", 1));
    view.request({ workspaceId: "peer::pc_b::w9", ref: { kind: "diff", workspaceId: "peer::pc_b::w9" }, nonce: 2, mode: "split-right" });
    expect(screen.getAllByText("差分: remote-repo").length).toBeGreaterThan(0);
  });

  it("ピアが接続中の間はセッションが未着でもペインを閉じず、接続後も無ければ閉じる", async () => {
    const { store, renderDock } = await setup();
    const view = renderDock(sessionRequest("s1", 1));
    view.request({ workspaceId: "peer::pc_b::w9", ref: { kind: "session", sessionId: "peer::pc_b::s9" }, nonce: 2, mode: "split-right" });
    expect(panes()).toHaveLength(2);
    const groupChanged = (seqId: number, status: "connecting" | "online") =>
      act(() =>
        store.onEnvelope({
          seq_id: seqId,
          timestamp_ms: seqId,
          event: {
            type: "peer_group_changed",
            local_peer: { peer_id: "pc_a", display_name: "PC_A", detected_lan_urls: [], lan_listener_active: false },
            group: { group_id: "g1", name: "home", role: "owner", coordinator_url: "https://example.invalid", candidate_urls: [], lan_enabled: false, created_at_ms: 1, updated_at_ms: 1 },
            members: [
              { peer_id: "pc_b", display_name: "Desk PC", role: "member", is_self: false, status, workspace_count: 1, session_count: 1, drivers: [] },
            ],
          },
        }),
      );

    groupChanged(2, "connecting");
    act(() =>
      store.onEnvelope({
        seq_id: 3,
        timestamp_ms: 3,
        event: { type: "peer_session_deleted", peer_id: "pc_b", session_id: "peer::pc_b::s9" },
      }),
    );
    expect(panes()).toHaveLength(2);

    groupChanged(4, "online");
    expect(panes()).toHaveLength(1);
    expect(screen.getByText("session:s1")).toBeTruthy();
  });

  it("1→2→3→4 分割で既存ペインを再マウントせず、5 枚目はアクティブペインへ置き、閉じると兄弟を昇格する", async () => {
    const { renderDock } = await setup();
    const view = renderDock(sessionRequest("s1", 1));
    const first = panes()[0];
    view.request(sessionRequest("s2", 2, "split-right"));
    view.request(sessionRequest("s3", 3, "split-down"));
    view.request(sessionRequest("s4", 4, "split-right"));
    expect(panes()).toHaveLength(4);
    expect(panes()[0]).toBe(first);
    expect(lifecycle.mounts.get("s1")).toBe(1);
    expect(lifecycle.unmounts.get("s1")).toBeUndefined();
    expect(panes()[3].dataset.active).toBe("true");

    view.request(sessionRequest("s5", 5, "split-right"));
    expect(panes()).toHaveLength(4);
    expect(within(panes()[3]).getByText("session:s5")).toBeTruthy();

    const area = panes().reduce((sum, pane) => sum + parseFloat(pane.style.width) * parseFloat(pane.style.height), 0);
    expect(area).toBeCloseTo(100 * 100);

    fireEvent.click(within(panes()[3]).getByRole("button", { name: "ペインを閉じる" }));
    expect(panes()).toHaveLength(3);
    expect(panes()[0]).toBe(first);
    expect(lifecycle.mounts.get("s1")).toBe(1);
  });
  it("ペイン上部に分割ボタンを出さず、空ペインは案内なしの空白にして複数ペイン時だけ閉じられる", async () => {
    const { renderDock, handle } = await setup();
    const view = renderDock(sessionRequest("s1", 1));
    expect(screen.queryByRole("button", { name: "右に分割" })).toBeNull();
    expect(screen.queryByRole("button", { name: "下に分割" })).toBeNull();

    act(() => handle.current!.splitActivePane("horizontal"));
    const empty = panes()[1];
    const clean = within(empty).getByTestId("dock-empty-clean");
    expect(clean.textContent).toBe("");
    expect(screen.queryByText("表示するセッションを選択")).toBeNull();
    expect(within(empty).getAllByRole("button").map((button) => button.getAttribute("aria-label"))).toEqual(["ペインを閉じる"]);
    expect(screen.queryByRole("button", { name: "右に分割" })).toBeNull();

    fireEvent.click(within(empty).getByRole("button", { name: "ペインを閉じる" }));
    expect(panes()).toHaveLength(1);

    view.request({ workspaceId: "w1", ref: { kind: "extension", panelTypeId: "missing", instanceId: "i1" }, nonce: 2, mode: "split-down" });
    expect(document.querySelector(".nx-pane-header .pane-actions")!.textContent).toBe("");
    expect(screen.getAllByRole("button", { name: "ペインを閉じる" })).toHaveLength(2);
    expect(screen.queryByRole("button", { name: "下に分割" })).toBeNull();
  });
  it("サッシをキーボードで ±5% 調整し、比率を 15〜85% に収める", async () => {
    const { renderDock } = await setup();
    renderDock(sessionRequest("s1", 1)).request(sessionRequest("s2", 2, "split-right"));
    const sash = screen.getByRole("separator", { name: "ペイン境界のサイズを変更" });
    expect(sash.getAttribute("aria-orientation")).toBe("vertical");
    fireEvent.keyDown(sash, { key: "ArrowRight" });
    expect(sash.getAttribute("aria-valuenow")).toBe("55");
    expect(panes()[0].style.width).toBe("55%");
    fireEvent.keyDown(sash, { key: "ArrowUp" });
    expect(sash.getAttribute("aria-valuenow")).toBe("55");
    for (let i = 0; i < 20; i++) fireEvent.keyDown(sash, { key: "ArrowLeft" });
    expect(sash.getAttribute("aria-valuenow")).toBe("15");
  });

  it("ハンドルと openRequest の mode で分割・閉鎖でき、同じパネルは重複させずフォーカスする", async () => {
    const { renderDock, handle } = await setup();
    const view = renderDock(sessionRequest("s1", 1));
    view.request(sessionRequest("s2", 2, "split-down"));
    expect(panes()).toHaveLength(2);
    view.request(sessionRequest("s1", 3, "split-right"));
    expect(panes()).toHaveLength(2);
    expect(panes()[0].dataset.active).toBe("true");

    act(() => handle.current!.splitActivePane("horizontal", { kind: "extension", panelTypeId: "none", instanceId: "i" }));
    expect(panes()).toHaveLength(3);
    act(() => handle.current!.closeActivePane());
    expect(panes()).toHaveLength(2);
    act(() => handle.current!.openPanel({ kind: "session", sessionId: "s2" }));
    expect(panes()[1].dataset.active).toBe("true");
  });

  it("サッシのポインタドラッグはネスト分岐の領域基準で比率を変え、主ボタン以外・0 幅・キャプチャ喪失では動かさない", async () => {
    const { renderDock } = await setup();
    const view = renderDock(sessionRequest("s1", 1));
    view.request(sessionRequest("s2", 2, "split-right"));
    view.request(sessionRequest("s3", 3, "split-right"));
    const root = document.querySelector<HTMLElement>(".nx-split-root")!;
    const rect = { left: 0, top: 0, width: 1000, height: 400 };
    vi.spyOn(root, "getBoundingClientRect").mockImplementation(() => ({ ...rect, right: rect.width, bottom: rect.height, x: 0, y: 0, toJSON: () => ({}) }));
    const sash = screen.getAllByRole("separator")[1];
    sash.setPointerCapture = () => {
      throw new Error("capture failed");
    };
    const drag = (clientX: number) => fireEvent.pointerMove(sash, { clientX, pointerType: "mouse", buttons: 1 });

    fireEvent.pointerDown(sash, { button: 0, pointerId: 1, pointerType: "mouse", buttons: 1 });
    drag(800);
    expect(sash.getAttribute("aria-valuenow")).toBe("60");
    expect(panes()[1].style.width).toBe("30%");
    fireEvent.pointerUp(sash);

    fireEvent.pointerDown(sash, { button: 2, pointerId: 1, pointerType: "mouse", buttons: 2 });
    drag(700);
    expect(sash.getAttribute("aria-valuenow")).toBe("60");

    fireEvent.pointerDown(sash, { button: 0, pointerId: 1, pointerType: "mouse", buttons: 1 });
    fireEvent.lostPointerCapture(sash, { pointerId: 1 });
    drag(700);
    expect(sash.getAttribute("aria-valuenow")).toBe("60");

    fireEvent.pointerDown(sash, { button: 0, pointerId: 1, pointerType: "mouse", buttons: 1 });
    fireEvent.pointerMove(sash, { clientX: 700, pointerType: "mouse", buttons: 0 });
    drag(700);
    expect(sash.getAttribute("aria-valuenow")).toBe("60");

    rect.width = 0;
    fireEvent.pointerDown(sash, { button: 0, pointerId: 1, pointerType: "mouse", buttons: 1 });
    expect(() => drag(700)).not.toThrow();
    expect(sash.getAttribute("aria-valuenow")).toBe("60");
    expect(panes()[1].style.width).toBe("30%");
  });

  it("非アクティブペインを閉じても、閉じる前のアクティブペインを維持する", async () => {
    const { renderDock } = await setup();
    const view = renderDock(sessionRequest("s1", 1));
    view.request(sessionRequest("s2", 2, "split-right"));
    view.request(sessionRequest("s3", 3, "split-right"));
    expect(panes()[2].dataset.active).toBe("true");
    const close = within(panes()[1]).getByRole("button", { name: "ペインを閉じる" });
    fireEvent.pointerDown(close);
    fireEvent.focus(close);
    fireEvent.click(close);
    expect(panes().map((pane) => pane.dataset.paneId)).toEqual(["pane-1", "pane-3"]);
    expect(panes()[1].dataset.active).toBe("true");

    fireEvent.pointerDown(panes()[0]);
    expect(panes()[0].dataset.active).toBe("true");
  });

  it("外部 key なしで workspaceId を切り替えても旧レイアウトを新ワークスペースへ漏らさず、保留中の保存は旧ワークスペースへ確定する", async () => {
    const { calls, renderDock } = await setup();
    vi.useFakeTimers();
    const view = renderDock(sessionRequest("s1", 1));
    view.request(sessionRequest("s2", 2, "split-right"));
    expect(savedLayouts(calls)).toHaveLength(0);

    view.switchWorkspace("w2");
    const saves = savedLayouts(calls).map((c) => c.params as { workspace_id: string; dock_layout_json: string });
    expect(saves.map((save) => save.workspace_id)).toEqual(["w1"]);
    expect(countLeavesOf(saves[0].dock_layout_json)).toBe(2);
    expect(panes()).toHaveLength(1);
    expect(screen.queryByText("session:s1")).toBeNull();
    expect(screen.getByTestId("dock-empty-clean")).toBeTruthy();

    vi.advanceTimersByTime(1_000);
    expect(savedLayouts(calls).map((c) => (c.params as { workspace_id: string }).workspace_id)).toEqual(["w1"]);
  });

  it("アンマウント時の保存は削除済みワークスペースへ送らない", async () => {
    const { store, calls, renderDock } = await setup();
    vi.useFakeTimers();
    const view = renderDock(sessionRequest("s1", 1));
    view.request(sessionRequest("s2", 2, "split-right"));
    store.onEnvelope({ seq_id: 2, timestamp_ms: 2, event: { type: "workspace_deleted", workspace_id: "w1" } });
    view.unmount();
    expect(savedLayouts(calls)).toHaveLength(0);
  });

  it("デバウンス後に version 2 のレイアウトを保存し、アンマウント時は保留分を即時保存する", async () => {
    const { store, calls, renderDock } = await setup();
    vi.useFakeTimers();
    const view = renderDock(sessionRequest("s1", 1));
    vi.advanceTimersByTime(300);
    view.request(sessionRequest("s2", 2, "split-down"));
    vi.advanceTimersByTime(399);
    expect(savedLayouts(calls)).toHaveLength(0);
    vi.advanceTimersByTime(1);
    expect(savedLayouts(calls)).toHaveLength(1);
    const saved = JSON.parse(store.getState().workspaces.w1.dock_layout_json!);
    expect(saved).toMatchObject({ version: 2, root: { kind: "branch", direction: "vertical" } });

    fireEvent.click(within(panes()[1]).getByRole("button", { name: "ペインを閉じる" }));
    view.unmount();
    expect(savedLayouts(calls)).toHaveLength(2);
  });

  it("旧 Dockview レイアウトを移行して表示し、移行結果を保存し直す", async () => {
    const legacy = JSON.stringify({
      grid: { root: { type: "branch", data: [{ type: "leaf", data: { views: ["session:s1"], activeView: "session:s1" } }] } },
      panels: { "session:s1": { id: "session:s1", contentComponent: "session", params: { sessionId: "s1" } } },
    });
    const { calls, renderDock } = await setup(legacy);
    vi.useFakeTimers();
    renderDock(null);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByText("session:s1")).toBeTruthy();
    vi.advanceTimersByTime(400);
    expect(savedLayouts(calls)).toHaveLength(1);
  });

  it("フォーク境界 #4 に登録した拡張パネルをワークスペース ID と引数付きで描画し、未登録なら案内を表示する", async () => {
    registerDockPanelExtension({
      panelTypeId: "notes",
      title: "Notes",
      component: ({ workspaceId, instanceId, params }) => <span>{`notes:${workspaceId}:${instanceId}:${params.topic}`}</span>,
    });
    const { renderDock } = await setup();
    const view = renderDock({
      workspaceId: "w1",
      ref: { kind: "extension", panelTypeId: "notes", instanceId: "i1", params: { topic: "t" } },
      nonce: 1,
    });
    expect(screen.getByText("notes:w1:i1:t")).toBeTruthy();
    expect(document.querySelector(".nx-pane-title")!.textContent).toBe("Notes");

    act(() => view.request({ workspaceId: "w1", ref: { kind: "extension", panelTypeId: "missing", instanceId: "i2" }, nonce: 2 }));
    const frame = document.querySelector<HTMLElement>('[data-panel-id="extension:missing:i2"]')!;
    expect(frame.querySelector(".nx-pane-body")!.textContent).toBe("拡張パネル missing が登録されていません。");
  });

  it("アクティブペインと全ペインのセッションを、復元・分割・フォーカス切替・閉鎖・ワークスペース切替で変化時だけ通知する", async () => {
    const restored = JSON.stringify({
      version: 2,
      activePaneId: "pane-2",
      root: {
        kind: "branch",
        id: "split-1",
        direction: "horizontal",
        ratio: 0.5,
        first: { kind: "leaf", id: "pane-1", panel: { id: "session:s1", ref: { kind: "session", sessionId: "s1" } } },
        second: { kind: "leaf", id: "pane-2", panel: { id: "session:s2", ref: { kind: "session", sessionId: "s2" } } },
      },
    });
    const { renderDock, onLayoutSessionsChange, handle } = await setup(restored);
    const view = renderDock(null);
    const last = () => onLayoutSessionsChange.mock.calls.at(-1)![0];
    expect(panes()).toHaveLength(2);
    expect(onLayoutSessionsChange).toHaveBeenCalledTimes(1);
    expect(last()).toEqual({ activeSessionId: "s2", openSessionIds: ["s1", "s2"] });

    fireEvent.pointerDown(panes()[0]);
    expect(last()).toEqual({ activeSessionId: "s1", openSessionIds: ["s1", "s2"] });
    fireEvent.pointerDown(panes()[0]);
    expect(onLayoutSessionsChange).toHaveBeenCalledTimes(2);

    act(() => handle.current!.splitActivePane("vertical"));
    expect(last()).toEqual({ activeSessionId: null, openSessionIds: ["s1", "s2"] });
    act(() => handle.current!.closeActivePane());
    expect(onLayoutSessionsChange).toHaveBeenCalledTimes(4);

    view.request(sessionRequest("s3", 1, "split-down"));
    expect(last()).toEqual({ activeSessionId: "s3", openSessionIds: ["s1", "s2", "s3"] });
    fireEvent.click(within(panes()[2]).getByRole("button", { name: "ペインを閉じる" }));
    expect(last().openSessionIds).toEqual(["s1", "s2"]);
    expect(last().activeSessionId).not.toBe("s3");

    view.switchWorkspace("w2");
    expect(last()).toEqual({ activeSessionId: null, openSessionIds: [] });
  });

  it("ディレクトリ消失中のワークスペースは回復バナーで再指定・再確認・登録解除を促す", async () => {
    const openRebindWorkspace = vi.fn();
    const shellActions = { openRebindWorkspace } as unknown as SessionRecoveryShellActions;
    const { renderDock, calls } = await setup(undefined, { w1: { root_missing: true }, shellActions });
    renderDock(null);

    const banner = screen.getByRole("alert");
    expect(banner.textContent).toContain("ワークスペースディレクトリが見つかりません");
    expect(banner.textContent).toContain("/work/w1");
    fireEvent.click(within(banner).getByRole("button", { name: "ディレクトリを再指定" }));
    expect(openRebindWorkspace).toHaveBeenCalledWith("w1");

    const listCalls = calls.filter((c) => c.method === "workspace.list").length;
    await act(async () => {
      fireEvent.click(within(banner).getByRole("button", { name: "再確認" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(calls.filter((c) => c.method === "workspace.list")).toHaveLength(listCalls + 1);

    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    fireEvent.click(within(banner).getByRole("button", { name: "ワークスペースを解除" }));
    expect(confirm).toHaveBeenCalled();
    expect(calls.some((c) => c.method === "workspace.delete")).toBe(false);
    confirm.mockRestore();
  });

  it("ディレクトリが存在するワークスペースには回復バナーを出さない", async () => {
    const { renderDock } = await setup();
    renderDock(null);
    expect(document.querySelector("[data-workspace-missing]")).toBeNull();
  });

  it("描画に失敗したパネルだけを回復画面へ置き換え、パネルを閉じられる", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    registerDockPanelExtension({
      panelTypeId: "notes",
      title: "Notes",
      component: () => {
        throw new Error("internal stack detail");
      },
    });
    const { renderDock } = await setup();
    const view = renderDock(sessionRequest("s1", 1));
    act(() =>
      view.request({ workspaceId: "w1", ref: { kind: "extension", panelTypeId: "notes", instanceId: "i1" }, nonce: 2, mode: "split-right" }),
    );

    const fallback = screen.getByRole("alert");
    expect(fallback.textContent).toContain("このパネルの表示中に問題が発生しました");
    expect(fallback.textContent).not.toContain("internal stack detail");
    expect(screen.getByText("session:s1")).toBeTruthy();

    fireEvent.click(within(fallback).getByRole("button", { name: "パネルを閉じる" }));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(panes()).toHaveLength(1);
    vi.restoreAllMocks();
  });
});
