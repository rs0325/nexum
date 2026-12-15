import type { NexumBootstrapConfig } from "@nexum/rpc-types";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FakeWebSocket, jsonResponse } from "../test-support";
import { createSameOriginBootstrapLoader, isCookieMode, takePairingToken } from "./bootstrap";
import { DEVICE_REVOKED_CLOSE_CODE, DaemonConnection, buildWsUrl, type SyncHandler } from "./connection";
import { buildPtyWsUrl } from "./pty-socket";

const cookieConfig: NexumBootstrapConfig = {
  daemon_http_url: "https://host.example.ts.net",
  daemon_ws_url: "wss://host.example.ts.net/ws",
  auth_token: "",
};
const info = { app_name: "Nexum", daemon_name: "nexumd", version: "0.6", pid: 1, uptime_ms: 1 };

function stubDaemon() {
  const fetchMock = vi.fn(async (url: string, _init?: RequestInit) =>
    url.endsWith("/health")
      ? jsonResponse({ status: "ok", version: "0.6", pid: 1, uptime_ms: 1 })
      : jsonResponse({ jsonrpc: "2.0", id: 1, result: info }),
  );
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

describe("takePairingToken", () => {
  afterEach(() => history.replaceState(null, "", "/"));

  it("#pair= のトークンを返し、URL と履歴から即座に消去する", () => {
    history.replaceState(null, "", "/app?x=1#pair=tok%2Bsecret");
    const replace = vi.spyOn(history, "replaceState");

    expect(takePairingToken()).toBe("tok+secret");
    expect(replace).toHaveBeenCalledWith(null, "", "/app?x=1");
    expect(window.location.hash).toBe("");
    expect(window.location.href).not.toContain("secret");
    replace.mockRestore();
  });

  it("不正なパーセントエンコードでも例外を投げず URL を消去して null を返す", () => {
    history.replaceState(null, "", "/#pair=%E0%A4%A");
    expect(takePairingToken()).toBeNull();
    expect(window.location.hash).toBe("");
  });

  it("フラグメントが無ければ URL を変更しない", () => {
    history.replaceState(null, "", "/#other");
    const replace = vi.spyOn(history, "replaceState");
    expect(takePairingToken()).toBeNull();
    expect(replace).not.toHaveBeenCalled();
    replace.mockRestore();
  });
});

describe("createSameOriginBootstrapLoader", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("/api/auth/status が状態 JSON を返せば同一オリジンの Cookie モード設定を返す", async () => {
    const fetchMock = vi.fn(async () =>
      jsonResponse({ authenticated: false, auth_mode: "unauthenticated", has_registered_passkeys: true }),
    );
    vi.stubGlobal("fetch", fetchMock);
    const config = await createSameOriginBootstrapLoader()(false);

    expect(fetchMock).toHaveBeenCalledWith("/api/auth/status", { credentials: "same-origin" });
    expect(config).toEqual({
      daemon_http_url: window.location.origin,
      daemon_ws_url: `ws://${window.location.host}/ws`,
      auth_token: "",
    });
    expect(isCookieMode(config)).toBe(true);
  });

  it("SPA フォールバックの HTML や 404 は nexumd 配信ではないとして null を返す", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response("<!doctype html>", { status: 200 })));
    expect(await createSameOriginBootstrapLoader()(false)).toBeNull();
    vi.stubGlobal("fetch", vi.fn(async () => new Response("", { status: 404 })));
    expect(await createSameOriginBootstrapLoader()(false)).toBeNull();
  });
});

describe("Cookie モード接続", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    FakeWebSocket.instances = [];
    vi.stubGlobal("WebSocket", FakeWebSocket);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("空トークンでは Authorization ヘッダと WS の token クエリを省略し、Cookie を同一オリジンで送る", async () => {
    const fetchMock = stubDaemon();
    const connection = new DaemonConnection(cookieConfig);
    connection.start();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));

    const init = fetchMock.mock.calls[1][1] as RequestInit;
    expect(init.credentials).toBe("same-origin");
    expect(init.headers).not.toHaveProperty("Authorization");
    expect(new URL(FakeWebSocket.latest.url).searchParams.has("token")).toBe(false);
    expect(buildPtyWsUrl(cookieConfig, "p1")).toBe("wss://host.example.ts.net/ws/pty/p1");
    connection.stop();
  });

  it("Loopback トークンモードは従来どおりトークンを付与する", () => {
    const loopback = { daemon_http_url: "http://127.0.0.1:1", daemon_ws_url: "ws://127.0.0.1:1/ws", auth_token: "t" };
    expect(new URL(buildWsUrl(loopback, 0)).searchParams.get("token")).toBe("t");
    expect(new URL(buildPtyWsUrl(loopback, "p1")).searchParams.get("token")).toBe("t");
    expect(isCookieMode(loopback)).toBe(false);
  });

  it("Cookie モードの初回 401 ではブートストラップを再取得せず即座に未認証へ遷移する", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) =>
        url.endsWith("/health") ? jsonResponse({ status: "ok", version: "0.6", pid: 1, uptime_ms: 1 }) : new Response("", { status: 401 }),
      ),
    );
    const loader = vi.fn(async () => cookieConfig);
    const connection = new DaemonConnection(null, loader);
    connection.start();
    await vi.waitFor(() => expect(connection.getSnapshot().status).toBe("unauthorized"));
    expect(loader).toHaveBeenCalledTimes(1);
    expect(loader).toHaveBeenCalledWith(false);
    connection.stop();
  });

  it("WS Close 4401（端末失効）で未認証へ遷移し、再接続ループを止める", async () => {
    stubDaemon();
    const sync: SyncHandler = {
      resumeSeqId: () => 0,
      onEnvelope: vi.fn(),
      onDisconnected: vi.fn(),
      onSequenceReset: vi.fn(),
    };
    const connection = new DaemonConnection(cookieConfig);
    connection.setSyncHandler(sync);
    connection.start();
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(1));

    FakeWebSocket.latest.serverClose(DEVICE_REVOKED_CLOSE_CODE);
    expect(sync.onDisconnected).toHaveBeenCalledTimes(1);
    expect(connection.getSnapshot()).toMatchObject({
      status: "unauthorized",
      deviceRevoked: true,
      lastError: "この端末は失効されました。再度ペアリングしてください。",
      nextRetryAt: null,
    });
    expect(JSON.stringify(connection.getSnapshot())).not.toContain("device_revoked");
    await vi.advanceTimersByTimeAsync(60_000);
    expect(FakeWebSocket.instances).toHaveLength(1);

    connection.reconnect();
    expect(connection.getSnapshot().deviceRevoked).toBe(false);
    await vi.waitFor(() => expect(FakeWebSocket.instances).toHaveLength(2));
    connection.stop();
  });
});
