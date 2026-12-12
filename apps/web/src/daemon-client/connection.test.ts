import type { NexumBootstrapConfig } from "@nexum/rpc-types";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeWebSocket, jsonResponse } from "../test-support";
import { DaemonConnection, buildWsUrl, retryDelayMs } from "./connection";

const config: NexumBootstrapConfig = {
  daemon_http_url: "http://127.0.0.1:47820",
  daemon_ws_url: "ws://127.0.0.1:47820/ws",
  auth_token: "tok/en+1",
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

  it("401 は未認証として自動再接続しない", async () => {
    stubDaemon(401);
    const connection = new DaemonConnection(config);
    connection.start();
    await vi.waitFor(() => expect(connection.getSnapshot().status).toBe("unauthorized"));
    await vi.advanceTimersByTimeAsync(60_000);
    expect(FakeWebSocket.instances).toHaveLength(0);
    expect(connection.getSnapshot().nextRetryAt).toBeNull();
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

  it("デーモン停止中は再接続待機になり、手動再接続で即座にやり直す", async () => {
    const fetchMock = vi.fn(async () => {
      throw new TypeError("Failed to fetch");
    });
    vi.stubGlobal("fetch", fetchMock);
    const connection = new DaemonConnection(config);
    connection.start();
    await vi.waitFor(() => expect(connection.getSnapshot().status).toBe("reconnecting"));
    expect(connection.getSnapshot().lastError).toBe("Failed to fetch");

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
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("buildWsUrl は初回接続で last_seq_id を付けない", () => {
    expect(buildWsUrl(config, 0)).toBe("ws://127.0.0.1:47820/ws?token=tok%2Fen%2B1");
  });

  it("バックオフは 1 秒から倍増し 30 秒で頭打ちになる", () => {
    expect([1, 2, 3, 6, 10].map(retryDelayMs)).toEqual([1000, 2000, 4000, 30000, 30000]);
  });
});
