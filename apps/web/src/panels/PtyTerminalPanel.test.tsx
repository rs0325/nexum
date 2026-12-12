import type { NexumBootstrapConfig } from "@nexum/rpc-types";
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { ConnectionSnapshot, DaemonConnection, RpcCaller } from "../daemon-client";
import "../i18n";
import PtyTerminalPanel from "./PtyTerminalPanel";

const mocks = vi.hoisted(() => ({
  terminals: [] as { dispose: ReturnType<typeof vi.fn> }[],
  fit: vi.fn(),
  sockets: [] as { config: unknown; close: ReturnType<typeof vi.fn>; sendResize: ReturnType<typeof vi.fn> }[],
}));

vi.mock("@xterm/xterm", () => ({
  Terminal: class {
    cols = 80;
    rows = 24;
    options: Record<string, unknown> = {};
    dispose = vi.fn();
    constructor() {
      mocks.terminals.push(this);
    }
    loadAddon() {}
    open() {}
    write() {}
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
  connectPtySocket: (config: unknown) => {
    const socket = { config, close: vi.fn(), sendResize: vi.fn(), sendInput: vi.fn() };
    mocks.sockets.push(socket);
    return socket;
  },
}));

const configA: NexumBootstrapConfig = { daemon_http_url: "http://a", daemon_ws_url: "ws://a/ws", auth_token: "a" };
const configB: NexumBootstrapConfig = { ...configA, auth_token: "b" };

function fakeConnection(config: NexumBootstrapConfig) {
  const listeners = new Set<() => void>();
  let snapshot = { config } as ConnectionSnapshot;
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
  };
}

async function renderPanel() {
  const rpc = (async (method: string) =>
    ({
      "workspace.list": { workspaces: [] },
      "driver.list": { drivers: [] },
      "session.list": { sessions: [] },
      "attention.list": { items: [] },
      "pty.list": {
        ptys: [{ pty_id: "p1", workspace_id: "w1", cwd: "/w", shell: "bash", cols: 80, rows: 24, alive: true, created_at_ms: 1 }],
      },
    })[method]) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "0.2", current_seq_id: 1 } });
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  const connection = fakeConnection(configA);
  const view = render(
    <CoreProvider value={{ store, connection: connection as unknown as DaemonConnection }}>
      <PtyTerminalPanel ptyId="p1" onRestarted={vi.fn()} onClose={vi.fn()} />
    </CoreProvider>,
  );
  return { view, connection };
}

describe("PtyTerminalPanel", () => {
  beforeEach(() => {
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
});
