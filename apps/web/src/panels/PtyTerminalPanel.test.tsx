import type { NexumBootstrapConfig } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { ConnectionSnapshot, ConnectionStatus, DaemonConnection, RpcCaller } from "../daemon-client";
import type { PtySocketHandlers } from "../daemon-client/pty-socket";
import i18n from "../i18n";
import PtyTerminalPanel from "./PtyTerminalPanel";

const mocks = vi.hoisted(() => ({
  terminals: [] as { dispose: ReturnType<typeof vi.fn>; reset: ReturnType<typeof vi.fn>; write: ReturnType<typeof vi.fn> }[],
  fit: vi.fn(),
  sockets: [] as {
    config: unknown;
    handlers: PtySocketHandlers;
    close: ReturnType<typeof vi.fn>;
    sendResize: ReturnType<typeof vi.fn>;
  }[],
}));

vi.mock("@xterm/xterm", () => ({
  Terminal: class {
    cols = 80;
    rows = 24;
    options: Record<string, unknown> = {};
    dispose = vi.fn();
    reset = vi.fn();
    write = vi.fn();
    constructor() {
      mocks.terminals.push(this);
    }
    loadAddon() {}
    open() {}
    onData() {}
    onResize() {}
  },
}));

vi.mock("@xterm/addon-fit", () => ({
  FitAddon: class {
    fit = mocks.fit;
  },
}));

vi.mock("../daemon-client/pty-socket", () => ({
  connectPtySocket: (config: unknown, _ptyId: string, handlers: PtySocketHandlers) => {
    const socket = { config, handlers, close: vi.fn(), sendResize: vi.fn(), sendInput: vi.fn() };
    mocks.sockets.push(socket);
    return socket;
  },
}));

const configA: NexumBootstrapConfig = { daemon_http_url: "http://a", daemon_ws_url: "ws://a/ws", auth_token: "a" };
const configB: NexumBootstrapConfig = { ...configA, auth_token: "b" };

function fakeConnection(config: NexumBootstrapConfig) {
  const listeners = new Set<() => void>();
  let snapshot = { config, status: "connected" } as ConnectionSnapshot;
  return {
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    getSnapshot: () => snapshot,
    setConfig(next: NexumBootstrapConfig) {
      snapshot = { ...snapshot, config: next };
      for (const listener of listeners) listener();
    },
    setStatus(status: ConnectionStatus) {
      snapshot = { ...snapshot, status };
      for (const listener of listeners) listener();
    },
  };
}

const PTY = { pty_id: "p1", workspace_id: "w1", cwd: "/w", shell: "bash", cols: 80, rows: 24, alive: true, created_at_ms: 1 };

async function renderPanel({ rootMissing = false, rootPath = "/w" } = {}) {
  const calls: { method: string; params: unknown }[] = [];
  const rpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    return {
      "workspace.list": {
        workspaces: [
          {
            workspace_id: "w1",
            name: "w1",
            root_path: rootPath,
            is_git_repo: false,
            sort_order: 0,
            is_collapsed: false,
            ...(rootMissing ? { root_missing: true } : {}),
            created_at_ms: 1,
            updated_at_ms: 1,
          },
        ],
      },
      "driver.list": { drivers: [] },
      "session.list": { sessions: [] },
      "attention.list": { items: [] },
      "pty.list": { ptys: [PTY] },
      "worktree.list": { worktrees: [] },
      "pty.create": { ...PTY, pty_id: "p2" },
    }[method];
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "0.2", current_seq_id: 1 } });
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  const connection = fakeConnection(configA);
  const onRestarted = vi.fn();
  const view = render(
    <CoreProvider value={{ store, connection: connection as unknown as DaemonConnection }}>
      <PtyTerminalPanel ptyId="p1" onRestarted={onRestarted} onClose={vi.fn()} />
    </CoreProvider>,
  );
  return { view, connection, calls, onRestarted };
}

describe("PtyTerminalPanel", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("ja");
    mocks.terminals.length = 0;
    mocks.sockets.length = 0;
    mocks.fit.mockReset();
    vi.stubGlobal(
      "ResizeObserver",
      class {
        observe() {}
        disconnect() {}
      },
    );
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockReturnValue(400);
    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(300);
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("fit() の例外で描画を中断せず、アンマウントで端末と接続を解放する", async () => {
    mocks.fit.mockImplementation(() => {
      throw new Error("char size unavailable");
    });
    const { view } = await renderPanel();
    expect(mocks.fit).toHaveBeenCalled();
    expect(mocks.sockets[0].sendResize).toHaveBeenCalledWith(80, 24);

    view.unmount();
    expect(mocks.sockets[0].close).toHaveBeenCalled();
    expect(mocks.terminals[0].dispose).toHaveBeenCalled();
  });

  it("接続設定の再同期に追従して PTY WebSocket を張り直す", async () => {
    const { connection } = await renderPanel();
    expect(mocks.sockets[0].config).toBe(configA);
    act(() => connection.setConfig(configB));
    expect(mocks.sockets[0].close).toHaveBeenCalled();
    expect(mocks.sockets[1].config).toBe(configB);
  });

  it("デーモン再接続で PTY WebSocket を張り直し、初回スナップショットの前に画面を初期化する", async () => {
    const { connection } = await renderPanel();
    const terminal = mocks.terminals[0];
    act(() => mocks.sockets[0].handlers.onOutput(new Uint8Array([0x61])));
    expect(terminal.reset).not.toHaveBeenCalled();

    act(() => mocks.sockets[0].handlers.onClose?.());
    act(() => connection.setStatus("reconnecting"));
    expect(mocks.sockets).toHaveLength(1);
    act(() => connection.setStatus("connected"));
    expect(mocks.sockets).toHaveLength(2);
    expect(mocks.sockets[0].close).toHaveBeenCalled();
    expect(mocks.sockets[1].config).toBe(configA);
    expect(mocks.sockets[1].sendResize).toHaveBeenCalledWith(80, 24);
    expect(mocks.terminals).toHaveLength(1);

    const snapshot = new Uint8Array([0x62]);
    act(() => mocks.sockets[1].handlers.onOutput(snapshot));
    expect(terminal.reset).toHaveBeenCalledTimes(1);
    expect(terminal.reset.mock.invocationCallOrder[0]).toBeLessThan(terminal.write.mock.invocationCallOrder[1]);
    expect(terminal.write).toHaveBeenLastCalledWith(snapshot);
    act(() => mocks.sockets[1].handlers.onOutput(new Uint8Array([0x63])));
    expect(terminal.reset).toHaveBeenCalledTimes(1);
  });

  it("旧ソケットの切断通知が再接続より後に届いても、旧ソケットを閉じて張り直し、遅れた通知を無視する", async () => {
    const { view, connection } = await renderPanel();
    const terminal = mocks.terminals[0];
    act(() => connection.setStatus("reconnecting"));
    act(() => connection.setStatus("connected"));
    expect(mocks.sockets[0].close).toHaveBeenCalledTimes(1);
    expect(mocks.sockets).toHaveLength(2);

    act(() => mocks.sockets[0].handlers.onClose?.());
    act(() => mocks.sockets[0].handlers.onOutput(new Uint8Array([0x61])));
    expect(view.container.querySelector(".tone-badge")?.getAttribute("data-tone")).toBe("running");
    expect(terminal.write).not.toHaveBeenCalled();

    const snapshot = new Uint8Array([0x62]);
    act(() => mocks.sockets[1].handlers.onOutput(snapshot));
    expect(terminal.reset).toHaveBeenCalledTimes(1);
    expect(terminal.write).toHaveBeenCalledWith(snapshot);
  });

  it("終了済みの PTY はデーモン再接続後も張り直さない", async () => {
    const { connection } = await renderPanel();
    act(() => mocks.sockets[0].handlers.onExit(0));
    act(() => mocks.sockets[0].handlers.onClose?.());
    act(() => connection.setStatus("connecting"));
    act(() => connection.setStatus("connected"));
    expect(mocks.sockets).toHaveLength(1);
  });

  it("切断中は再接続ボタンで PTY WebSocket を張り直す", async () => {
    await renderPanel();
    expect(screen.queryByRole("button", { name: "ターミナルへ再接続" })).toBeNull();
    act(() => mocks.sockets[0].handlers.onClose?.());

    fireEvent.click(screen.getByRole("button", { name: "ターミナルへ再接続" }));
    expect(mocks.sockets[0].close).toHaveBeenCalled();
    expect(mocks.sockets).toHaveLength(2);
    expect(mocks.terminals).toHaveLength(1);
    expect(screen.queryByRole("button", { name: "ターミナルへ再接続" })).toBeNull();
  });

  it("終了後は同じ作業ディレクトリで新しいターミナルを起動する", async () => {
    const { calls, onRestarted } = await renderPanel();
    act(() => mocks.sockets[0].handlers.onExit(0));

    fireEvent.click(screen.getByRole("button", { name: "ターミナルを再起動" }));
    await vi.waitFor(() => expect(onRestarted).toHaveBeenCalledWith(expect.objectContaining({ pty_id: "p2" })));
    expect(calls.find((c) => c.method === "pty.create")?.params).toMatchObject({ workspace_id: "w1", cwd: "/w" });
  });

  it("再割り当てでルート外になった旧作業ディレクトリではなく現在のルートで再起動する", async () => {
    const { calls, onRestarted } = await renderPanel({ rootPath: "/moved" });
    act(() => mocks.sockets[0].handlers.onExit(0));

    fireEvent.click(screen.getByRole("button", { name: "ターミナルを再起動" }));
    await vi.waitFor(() => expect(onRestarted).toHaveBeenCalled());
    expect(calls.find((c) => c.method === "pty.create")?.params).toMatchObject({ workspace_id: "w1", cwd: "/moved" });
  });

  it("ワークスペースのディレクトリが消失している間はターミナルを再起動できない", async () => {
    await renderPanel({ rootMissing: true });
    act(() => mocks.sockets[0].handlers.onExit(1));
    expect((screen.getByRole("button", { name: "ターミナルを再起動" }) as HTMLButtonElement).disabled).toBe(true);
  });
});
