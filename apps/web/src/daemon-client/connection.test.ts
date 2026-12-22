import type { NexumBootstrapConfig } from "@nexum/rpc-types";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeWebSocket, jsonResponse } from "../test-support";
import { DaemonConnection, buildWsUrl, retryDelayMs } from "./connection";

const config: NexumBootstrapConfig = {
  daemon_http_url: "http://127.0.0.1:47820",
  daemon_ws_url: "ws://127.0.0.1:47820/ws",
  auth_token: "tok/en+1",
};
const refreshedConfig: NexumBootstrapConfig = {
  daemon_http_url: "http://127.0.0.1:47821",
  daemon_ws_url: "ws://127.0.0.1:47821/ws",
  auth_token: "new-token-2",
};
const health = { status: "ok", version: "0.1", pid: 42, uptime_ms: 1000 };
const info = { app_name: "Nexum", daemon_name: "nexumd", version: "0.1", pid: 42, uptime_ms: 1000 };

function stubDaemon(rpcStatus = 200) {
  const fetchMock = vi.fn(async (url: string) =>
    url.endsWith("/health")
      ? jsonResponse(health)
      : rpcStatus === 200
        ? jsonResponse({ jsonrpc: "2.0", id: 1, result: info })
        : jsonResponse({ jsonrpc: "2.0", id: 1, error: { code: "unauthorized", message: "no" } }, rpcStatus),
  );
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

describe("DaemonConnection", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    FakeWebSocket.instances = [];
    vi.stubGlobal("WebSocket", FakeWebSocket);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("health → 認証付き system.info → /ws の順に接続し seq_id とハートビートを反映する", async () => {
    const fetchMock = stubDaemon();
    const connection = new DaemonConnection(config);
    connection.start();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));

    expect(fetchMock.mock.calls[0][0]).toBe("http://127.0.0.1:47820/health");
    const [rpcUrl, rpcInit] = fetchMock.mock.calls[1] as unknown as [string, RequestInit];
    expect(rpcUrl).toBe("http://127.0.0.1:47820/api/rpc");
    expect(rpcInit.headers).toMatchObject({ Authorization: "Bearer tok/en+1", "Content-Type": "application/json" });
    expect(JSON.parse(String(rpcInit.body))).toMatchObject({ jsonrpc: "2.0", method: "system.info" });
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("token")).toBe("tok/en+1");
    expect(connection.getSnapshot().info).toEqual(info);
    expect(connection.getSnapshot().bootstrapReady).toBe(true);

    FakeWebSocket.latest.emit({
      seq_id: 5,
      timestamp_ms: 1,
      event: { type: "connected", server_version: "0.1", current_seq_id: 5 },
    });
    expect(connection.getSnapshot()).toMatchObject({ status: "connected", lastSeqId: 5 });

    FakeWebSocket.latest.emit({ seq_id: 6, timestamp_ms: 2000, event: { type: "heartbeat", uptime_ms: 9000 } });
    expect(connection.getSnapshot()).toMatchObject({ lastSeqId: 6, uptimeMs: 9000, lastHeartbeatAt: 2000 });
    connection.stop();
  });

  it("非同期ブートストラップ待機中は connecting / bootstrapReady=false とし解決後に接続する", async () => {
    stubDaemon();
    let resolveLoader!: (cfg: NexumBootstrapConfig | null) => void;
    const loader = vi.fn(() => new Promise<NexumBootstrapConfig | null>((r) => (resolveLoader = r)));
    const connection = new DaemonConnection(null, loader);

    expect(connection.getSnapshot()).toMatchObject({
      status: "connecting",
      bootstrapReady: false,
      config: null,
    });

    connection.start();
    expect(loader).toHaveBeenCalledWith(false);

    resolveLoader(config);
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    expect(connection.getSnapshot()).toMatchObject({
      bootstrapReady: true,
      config,
    });
    connection.stop();
  });

  it("非同期ブートストラップ失敗時は status=error / bootstrapReady=false を維持し reconnect() で復旧できる", async () => {
    stubDaemon();
    let attempt = 0;
    const loader = vi.fn(async () => {
      attempt += 1;
      if (attempt === 1) throw new Error("daemon start failed");
      return refreshedConfig;
    });
    const connection = new DaemonConnection(null, loader);
    connection.start();

    await vi.waitFor(() => expect(connection.getSnapshot().status).toBe("error"));
    expect(connection.getSnapshot().bootstrapReady).toBe(false);
    expect(connection.getSnapshot().lastError).toBe("daemon start failed");

    connection.reconnect();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    expect(loader).toHaveBeenCalledTimes(2);
    expect(loader).toHaveBeenLastCalledWith(true);
    expect(connection.getSnapshot()).toMatchObject({
      bootstrapReady: true,
      config: refreshedConfig,
    });
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("token")).toBe("new-token-2");
    connection.stop();
  });

  it("bootstrapLoader がある状態で reconnect() を呼ぶと最新トークン・ポートを再取得して再接続する", async () => {
    stubDaemon();
    let current = config;
    const loader = vi.fn(async () => current);
    const connection = new DaemonConnection(config, loader);
    connection.start();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    FakeWebSocket.latest.emit({
      seq_id: 9,
      timestamp_ms: 1,
      event: { type: "connected", server_version: "0.1", current_seq_id: 9 },
    });

    current = refreshedConfig;
    connection.reconnect();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2));
    expect(loader).toHaveBeenCalledWith(true);
    expect(connection.getSnapshot().config).toEqual(refreshedConfig);
    expect(connection.getSnapshot().lastSeqId).toBe(0);
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("token")).toBe("new-token-2");
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("last_seq_id")).toBeNull();
    connection.stop();
  });

  it("401 はローダなしの場合に未認証として自動再接続しない", async () => {
    stubDaemon(401);
    const connection = new DaemonConnection(config);
    connection.start();
    await vi.waitFor(() => expect(connection.getSnapshot().status).toBe("unauthorized"));
    await vi.advanceTimersByTimeAsync(60_000);
    expect(FakeWebSocket.instances).toHaveLength(0);
    expect(connection.getSnapshot().nextRetryAt).toBeNull();
  });

  it("401 検知時に bootstrapLoader(true) で 1 回だけ最新トークンを再取得して即再接続する", async () => {
    const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
      if (url.endsWith("/health")) return jsonResponse(health);
      const auth = (init?.headers as Record<string, string> | undefined)?.Authorization;
      if (auth === "Bearer new-token-2") {
        return jsonResponse({ jsonrpc: "2.0", id: 1, result: info });
      }
      return jsonResponse({ jsonrpc: "2.0", id: 1, error: { code: "unauthorized", message: "stale" } }, 401);
    });
    vi.stubGlobal("fetch", fetchMock);

    const loader = vi.fn(async () => refreshedConfig);
    const connection = new DaemonConnection(config, loader);
    connection.start();

    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    expect(loader).toHaveBeenCalledTimes(1);
    expect(loader).toHaveBeenCalledWith(true);
    expect(connection.getSnapshot().config).toEqual(refreshedConfig);
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("token")).toBe("new-token-2");
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("last_seq_id")).toBeNull();
    connection.stop();
  });

  it("401 後のトークン再取得でも 401 が続く場合は unauthorized に遷移する", async () => {
    stubDaemon(401);
    const loader = vi.fn(async () => refreshedConfig);
    const connection = new DaemonConnection(config, loader);
    connection.start();

    await vi.waitFor(() => expect(connection.getSnapshot().status).toBe("unauthorized"));
    expect(loader).toHaveBeenCalledTimes(1);
    expect(FakeWebSocket.instances).toHaveLength(0);
    connection.stop();
  });

  it("resyncBootstrap は設定変化時に lastSeqId=0 で即再接続し、不変かつ接続中なら既存 WS を維持する", async () => {
    stubDaemon();
    let current = config;
    const loader = vi.fn(async () => current);
    const connection = new DaemonConnection(config, loader);
    connection.start();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    FakeWebSocket.latest.emit({
      seq_id: 7,
      timestamp_ms: 1,
      event: { type: "connected", server_version: "0.1", current_seq_id: 7 },
    });
    expect(connection.getSnapshot()).toMatchObject({ status: "connected", lastSeqId: 7 });

    // 設定不変かつ接続中なら既存 WS を維持する
    await connection.resyncBootstrap();
    expect(FakeWebSocket.instances).toHaveLength(1);
    expect(FakeWebSocket.latest.closed).toBe(false);

    // 外部再起動でトークン・ポートが変化したら lastSeqId=0 で即再接続する
    current = refreshedConfig;
    await connection.resyncBootstrap();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2));
    expect(FakeWebSocket.instances[0].closed).toBe(true);
    expect(connection.getSnapshot().lastSeqId).toBe(0);
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("token")).toBe("new-token-2");
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("last_seq_id")).toBeNull();
    connection.stop();
  });

  it("切断後は指数バックオフで再接続し last_seq_id を付与する", async () => {
    stubDaemon();
    const connection = new DaemonConnection(config);
    connection.start();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    FakeWebSocket.latest.emit({
      seq_id: 3,
      timestamp_ms: 1,
      event: { type: "connected", server_version: "0.1", current_seq_id: 3 },
    });

    FakeWebSocket.latest.serverClose();
    expect(connection.getSnapshot()).toMatchObject({ status: "reconnecting", retryAttempt: 1 });
    await vi.advanceTimersByTimeAsync(retryDelayMs(1) - 1);
    expect(FakeWebSocket.instances).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1);
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2));
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("last_seq_id")).toBe("3");

    FakeWebSocket.latest.serverClose();
    expect(connection.getSnapshot().retryAttempt).toBe(2);
    expect(connection.getSnapshot().nextRetryAt).toBe(Date.now() + retryDelayMs(2));
    connection.stop();
  });

  it("RPC 失敗・ブートストラップ失敗・WS 切断の lastError に内部値を格納しない", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) =>
        url.endsWith("/health")
          ? jsonResponse(health)
          : jsonResponse({
              jsonrpc: "2.0",
              id: 1,
              error: { code: "db_operation_failed", message: "SQLITE_BUSY at /home/dev/.nexum/state.db", data: { table: "x" } },
            }),
      ),
    );
    const connection = new DaemonConnection(config);
    connection.start();
    await vi.waitFor(() => expect(connection.getSnapshot().status).toBe("error"));
    const rpcError = connection.getSnapshot().lastError ?? "";
    expect(rpcError).not.toMatch(/db_operation_failed|SQLITE|home|table/);
    expect(connection.getSnapshot().deviceRevoked).toBe(false);
    connection.stop();

    const loader = vi.fn(async () => {
      throw new Error("failed to read C:\Users\dev\AppData\nexum\bootstrap.json: os error 2");
    });
    const bootstrapping = new DaemonConnection(null, loader);
    bootstrapping.start();
    await vi.waitFor(() => expect(bootstrapping.getSnapshot().status).toBe("error"));
    expect(bootstrapping.getSnapshot().lastError).toBe("処理に失敗しました。しばらく待ってから再度お試しください。");
    bootstrapping.stop();

    stubDaemon();
    const live = new DaemonConnection(config);
    live.start();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    FakeWebSocket.latest.serverClose();
    expect(live.getSnapshot()).toMatchObject({
      status: "reconnecting",
      lastError: "通信に接続できませんでした。接続状態を確認してください。",
      deviceRevoked: false,
    });
    live.stop();
  });

  it("デーモン停止中は再接続待機になり、手動再接続で即座にやり直す", async () => {
    const fetchMock = vi.fn(async () => {
      throw new TypeError("Failed to fetch");
    });
    vi.stubGlobal("fetch", fetchMock);
    const connection = new DaemonConnection(config);
    connection.start();
    await vi.waitFor(() => expect(connection.getSnapshot().status).toBe("reconnecting"));
    expect(connection.getSnapshot().lastError).toBe("通信に接続できませんでした。接続状態を確認してください。");

    stubDaemon();
    connection.reconnect();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    connection.stop();
    expect(FakeWebSocket.latest.closed).toBe(true);
  });

  it("接続設定がなければ未設定のまま何もしない", () => {
    const fetchMock = stubDaemon();
    const connection = new DaemonConnection(null);
    connection.start();
    expect(connection.getSnapshot().status).toBe("unconfigured");
    expect(connection.getSnapshot().bootstrapReady).toBe(true);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("同期ハンドラへ封筒・切断・系列リセットを通知し、確定 seq_id を last_seq_id に使う", async () => {
    stubDaemon();
    let current = config;
    const loader = vi.fn(async () => current);
    const sync = {
      resumeSeqId: vi.fn(() => 2),
      onEnvelope: vi.fn(),
      onDisconnected: vi.fn(),
      onSequenceReset: vi.fn(),
    };
    const connection = new DaemonConnection(config, loader);
    connection.setSyncHandler(sync);
    connection.start();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    expect(new URL(FakeWebSocket.latest.url).searchParams.get("last_seq_id")).toBe("2");

    const connectedEnvelope = {
      seq_id: 8,
      timestamp_ms: 1,
      event: { type: "connected" as const, server_version: "0.2", current_seq_id: 8 },
    };
    FakeWebSocket.latest.emit(connectedEnvelope);
    expect(sync.onEnvelope).toHaveBeenCalledWith(connectedEnvelope);

    FakeWebSocket.latest.serverClose();
    expect(sync.onDisconnected).toHaveBeenCalledTimes(1);
    expect(sync.onSequenceReset).not.toHaveBeenCalled();

    current = refreshedConfig;
    await connection.resyncBootstrap();
    expect(sync.onSequenceReset).toHaveBeenCalledTimes(1);
    connection.stop();
  });

  it.each([
    [403, "forbidden_origin", "DaemonRpcError"],
    [403, "unauthorized", "DaemonUnauthorizedError"],
    [401, "session_expired", "DaemonRpcError"],
  ])("HTTP %i でも %s を識別する", async (status, code, name) => {
    const error = { code, message: "拒否" };
    vi.stubGlobal("fetch", async () => jsonResponse({ jsonrpc: "2.0", id: 1, error }, status));
    await expect(new DaemonConnection(config).callRpc("workspace.list")).rejects.toMatchObject(
      name === "DaemonRpcError" ? { name, rpcError: error } : { name },
    );
  });

  it("起動時の HTTP 403 forbidden_origin は再接続を予約せずエラーにする", async () => {
    vi.stubGlobal("fetch", async (url: string) =>
      url.endsWith("/health")
        ? jsonResponse(health)
        : jsonResponse({ jsonrpc: "2.0", id: 1, error: { code: "forbidden_origin", message: "拒否" } }, 403),
    );
    const connection = new DaemonConnection(config);
    connection.start();
    await vi.waitFor(() => expect(connection.getSnapshot().status).toBe("error"));
    expect(connection.getSnapshot()).toMatchObject({ retryAttempt: 0, nextRetryAt: null });
    connection.stop();
  });

  it("プロキシの HTML エラーは HTTP ステータスを保持する", async () => {
    vi.stubGlobal("fetch", async () => new Response("<html>", { status: 502 }));
    await expect(new DaemonConnection(config).callRpc("workspace.list")).rejects.toThrow("HTTP 502");
  });

  it("callRpc は現在の設定で params 付きの JSON-RPC を送る", async () => {
    const fetchMock = vi.fn(async () => jsonResponse({ jsonrpc: "2.0", id: 1, result: { workspaces: [] } }));
    vi.stubGlobal("fetch", fetchMock);
    const connection = new DaemonConnection(config);
    await expect(connection.callRpc("workspace.delete", { workspace_id: "w1" })).resolves.toEqual({ workspaces: [] });
    const [, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(JSON.parse(String(init.body))).toMatchObject({ method: "workspace.delete", params: { workspace_id: "w1" } });

    await connection.callRpc("workspace.list");
    const [, listInit] = fetchMock.mock.calls[1] as unknown as [string, RequestInit];
    expect(JSON.parse(String(listInit.body))).not.toHaveProperty("params");
    await expect(new DaemonConnection(null).callRpc("workspace.list")).rejects.toThrow("not configured");
  });

  it("buildWsUrl は初回接続で last_seq_id を付けない", () => {
    expect(buildWsUrl(config, 0)).toBe("ws://127.0.0.1:47820/ws?token=tok%2Fen%2B1");
  });

  it("バックオフは 1 秒から倍増し 30 秒で頭打ちになる", () => {
    expect([1, 2, 3, 6, 10].map(retryDelayMs)).toEqual([1000, 2000, 4000, 30000, 30000]);
  });

  it("通常イベントとハートビート受信では subscribe リスナーに通知せず subscribeDetail のみ更新する", async () => {
    stubDaemon();
    const connection = new DaemonConnection(config);
    const stateListener = vi.fn();
    const detailListener = vi.fn();
    const unsubState = connection.subscribe(stateListener);
    const unsubDetail = connection.subscribeDetail(detailListener);

    connection.start();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));
    FakeWebSocket.latest.emit({
      seq_id: 10,
      timestamp_ms: 1000,
      event: { type: "connected", server_version: "0.1", current_seq_id: 10 },
    });

    const stateSnapshotBefore = connection.getStateSnapshot();
    stateListener.mockClear();
    detailListener.mockClear();

    FakeWebSocket.latest.emit({
      seq_id: 11,
      timestamp_ms: 1100,
      event: {
        type: "agent_event",
        session_id: "s1",
        event: { kind: "text_delta", turn_id: "t1", delta: "hello" },
      },
    });
    expect(stateListener).not.toHaveBeenCalled();
    expect(connection.getStateSnapshot()).toBe(stateSnapshotBefore);
    expect(detailListener).toHaveBeenCalledTimes(1);
    expect(connection.getSnapshot().lastSeqId).toBe(11);

    FakeWebSocket.latest.emit({
      seq_id: 12,
      timestamp_ms: 2000,
      event: { type: "heartbeat", uptime_ms: 5000 },
    });
    expect(stateListener).not.toHaveBeenCalled();
    expect(connection.getStateSnapshot()).toBe(stateSnapshotBefore);
    expect(detailListener).toHaveBeenCalledTimes(2);
    expect(connection.getSnapshot()).toMatchObject({ lastSeqId: 12, uptimeMs: 5000, lastHeartbeatAt: 2000 });

    // 切断時は状態変化として subscribe・subscribeDetail の双方へ通知する
    FakeWebSocket.latest.serverClose();
    expect(stateListener).toHaveBeenCalledTimes(1);
    expect(connection.getStateSnapshot()).not.toBe(stateSnapshotBefore);
    expect(connection.getStateSnapshot().status).toBe("reconnecting");
    expect(detailListener).toHaveBeenCalledTimes(3);

    unsubState();
    unsubDetail();
    connection.stop();
  });
});
