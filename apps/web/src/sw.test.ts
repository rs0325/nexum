import { describe, expect, it, vi } from "vitest";
import source from "../public/sw.js?raw";
import { OPEN_ATTENTION_MESSAGE } from "./deep-link";

type Listener = (event: Record<string, unknown>) => void;

/** `public/sw.js` を偽の Service Worker グローバルで評価し、登録されたリスナーを返す。 */
function loadWorker(windows: { url: string; postMessage: ReturnType<typeof vi.fn>; focus: ReturnType<typeof vi.fn> }[] = []) {
  const listeners: Record<string, Listener> = {};
  const cachePut = vi.fn(async () => {});
  const caches = {
    open: vi.fn(async () => ({ put: cachePut })),
    match: vi.fn(async () => undefined),
    keys: vi.fn(async () => []),
    delete: vi.fn(async () => true),
  };
  const fetchMock = vi.fn(async () => ({
    status: 200,
    type: "basic",
    clone: () => ({ status: 200, type: "basic" }),
  }));
  const self = {
    location: { origin: "https://host.example.ts.net" },
    addEventListener: (type: string, listener: Listener) => (listeners[type] = listener),
    skipWaiting: vi.fn(),
    registration: { showNotification: vi.fn(async () => {}) },
    clients: { claim: vi.fn(), matchAll: vi.fn(async () => windows), openWindow: vi.fn(async () => null) },
  };
  new Function("self", "caches", "fetch", source)(self, caches, fetchMock);
  return { listeners, self, caches, cachePut, fetchMock };
}

async function dispatch(listener: Listener, event: Record<string, unknown>) {
  let pending: Promise<unknown> = Promise.resolve();
  listener({ ...event, waitUntil: (p: Promise<unknown>) => (pending = p), respondWith: vi.fn() });
  await pending;
}

describe("sw.js", () => {
  it("外部依存なしで 3 KB 未満に収まる", () => {
    expect(Buffer.byteLength(source)).toBeLessThan(3 * 1024);
    expect(source).not.toMatch(/importScripts|import\s/);
  });

  it("/api/* と /ws* には応答せず常にネットワークへ直結する", () => {
    const { listeners } = loadWorker();
    for (const path of ["/api", "/api/rpc", "/api/auth/status", "/ws", "/ws/pty/p1"]) {
      const respondWith = vi.fn();
      listeners.fetch({
        request: { method: "GET", mode: "navigate", destination: "document", url: `https://host.example.ts.net${path}` },
        respondWith,
      });
      expect(respondWith).not.toHaveBeenCalled();
    }
  });

  it("/notices と /third-party-notices.html はキャッシュせず / シェルキャッシュを上書きしない", () => {
    const { listeners, cachePut } = loadWorker();
    for (const path of ["/notices", "/notices/details", "/third-party-notices.html"]) {
      const respondWith = vi.fn();
      listeners.fetch({
        request: { method: "GET", mode: "navigate", destination: "document", url: `https://host.example.ts.net${path}` },
        respondWith,
      });
      expect(respondWith).not.toHaveBeenCalled();
    }
    expect(cachePut).not.toHaveBeenCalled();
  });

  it("mode: navigate でも destination: iframe は / シェルキャッシュを上書きせず、document のみキャッシュする", async () => {
    const { listeners, cachePut } = loadWorker();
    const iframeRespond = vi.fn();
    listeners.fetch({
      request: { method: "GET", mode: "navigate", destination: "iframe", url: "https://host.example.ts.net/embed" },
      respondWith: iframeRespond,
    });
    expect(iframeRespond).not.toHaveBeenCalled();
    expect(cachePut).not.toHaveBeenCalled();

    let docPromise: Promise<unknown> | undefined;
    listeners.fetch({
      request: { method: "GET", mode: "navigate", destination: "document", url: "https://host.example.ts.net/" },
      respondWith: (p: Promise<unknown>) => {
        docPromise = p;
      },
    });
    expect(docPromise).toBeDefined();
    await docPromise;
    await Promise.resolve();
    expect(cachePut).toHaveBeenCalledWith("/", expect.objectContaining({ status: 200 }));
  });

  it("push はペイロードから通知を表示し、読めないペイロードでも必ず通知する", async () => {
    const { listeners, self } = loadWorker();
    const payload = { title: "承認待ち", body: "ツール実行", tag: "a1", url: "https://evil.example/x", attention_id: "a1" };
    await dispatch(listeners.push, { data: { json: () => payload } });
    expect(self.registration.showNotification).toHaveBeenLastCalledWith("承認待ち", {
      body: "ツール実行",
      tag: "a1",
      data: { url: "/?view=triage&attention=a1", attentionId: "a1" },
    });

    await dispatch(listeners.push, { data: { json: () => JSON.parse("{") } });
    expect(self.registration.showNotification).toHaveBeenCalledTimes(2);
  });

  it("notificationclick は既存ウィンドウをフォーカスして要対応を開かせ、無ければ新規ウィンドウで開く", async () => {
    const client = { url: "https://host.example.ts.net/", postMessage: vi.fn(), focus: vi.fn() };
    const notification = { close: vi.fn(), data: { url: "/?view=triage&attention=a1", attentionId: "a1" } };
    const withWindow = loadWorker([client]);
    await dispatch(withWindow.listeners.notificationclick, { notification });
    expect(notification.close).toHaveBeenCalled();
    expect(client.postMessage).toHaveBeenCalledWith({ type: OPEN_ATTENTION_MESSAGE, attentionId: "a1" });
    expect(client.focus).toHaveBeenCalled();

    const empty = loadWorker();
    await dispatch(empty.listeners.notificationclick, { notification });
    expect(empty.self.clients.openWindow).toHaveBeenCalledWith("/?view=triage&attention=a1");
  });

  const unsafeUrls = ["https://evil.example/x", "javascript:alert(1)", "//evil.example/x", "/\\evil.example/x", "/\t/evil.example"];

  it("push は同一オリジン相対パス以外の URL を既定の遷移先へ置き換える", async () => {
    const { listeners, self } = loadWorker();
    for (const url of unsafeUrls) {
      await dispatch(listeners.push, { data: { json: () => ({ url }) } });
      expect(self.registration.showNotification).toHaveBeenLastCalledWith("Attention", {
        body: "",
        tag: undefined,
        data: { url: "/", attentionId: "" },
      });
    }
    await dispatch(listeners.push, { data: { json: () => ({ url: "/?view=triage" }) } });
    expect(self.registration.showNotification).toHaveBeenLastCalledWith("Attention", expect.objectContaining({ data: { url: "/?view=triage", attentionId: "" } }));
  });

  it("notificationclick は通知データの不正な URL を開かずルートへフォールバックする", async () => {
    for (const url of unsafeUrls) {
      const { listeners, self } = loadWorker();
      await dispatch(listeners.notificationclick, { notification: { close: vi.fn(), data: { url } } });
      expect(self.clients.openWindow).toHaveBeenCalledWith("/");
    }
  });
});
