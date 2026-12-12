import { afterEach, describe, expect, it, vi } from "vitest";
import { base64UrlToBytes, createPasskey, getPasskey, subscribeBrowserPush } from "./remote-auth";

const VAPID = "BEl62iUYgUivxIkv69yViEuiBIa-Ib9-SkvMeAtA3LFgDzkrxZJjSgSnfckjBJuBkr3qBUYIHBQFLXYp5Nksh8U";
const bytes = (...values: number[]) => new Uint8Array(values).buffer;

function fakeSubscription(overrides: Partial<PushSubscription> = {}) {
  return {
    endpoint: "https://push.example/sub",
    options: { applicationServerKey: base64UrlToBytes(VAPID).buffer, userVisibleOnly: true },
    getKey: (name: string) => (name === "p256dh" ? bytes(0xfb, 0xff, 0xfe) : bytes(0xff, 0xef)),
    toJSON: () => ({ endpoint: "https://push.example/sub", keys: {} }),
    unsubscribe: vi.fn(async () => true),
    ...overrides,
  } as unknown as PushSubscription;
}

function stubPush(existing: PushSubscription | null, created = fakeSubscription()) {
  const pushManager = { getSubscription: vi.fn(async () => existing), subscribe: vi.fn(async () => created) };
  vi.stubGlobal("Notification", { requestPermission: vi.fn(async () => "granted") });
  Object.defineProperty(navigator, "serviceWorker", { configurable: true, value: { ready: Promise.resolve({ pushManager }) } });
  return pushManager;
}

describe("subscribeBrowserPush", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("getKey() の ArrayBuffer を無パディング base64url で返す", async () => {
    stubPush(null);
    expect(await subscribeBrowserPush(VAPID)).toEqual({
      endpoint: "https://push.example/sub",
      p256dh_b64url: "-__-",
      auth_b64url: "_-8",
    });
  });

  it("getKey() が無ければ toJSON() の標準 Base64 を無パディング base64url へ正規化する", async () => {
    stubPush(
      fakeSubscription({
        getKey: undefined,
        toJSON: () => ({ endpoint: "https://push.example/sub", keys: { p256dh: "+//+", auth: "/+8=" } }),
      } as Partial<PushSubscription>),
    );
    expect(await subscribeBrowserPush(VAPID)).toMatchObject({ p256dh_b64url: "-__-", auth_b64url: "_-8" });
  });

  it("既存購読の VAPID 鍵が異なれば解除して購読し直す", async () => {
    const stale = fakeSubscription({ options: { applicationServerKey: bytes(1, 2, 3), userVisibleOnly: true } });
    const pushManager = stubPush(stale);
    await subscribeBrowserPush(VAPID);
    expect(stale.unsubscribe).toHaveBeenCalled();
    expect(pushManager.subscribe).toHaveBeenCalledTimes(1);
  });

  it("同じ VAPID 鍵の既存購読はそのまま使う", async () => {
    const current = fakeSubscription();
    const pushManager = stubPush(current);
    await subscribeBrowserPush(VAPID);
    expect(current.unsubscribe).not.toHaveBeenCalled();
    expect(pushManager.subscribe).not.toHaveBeenCalled();
  });

  it("鍵が欠けていれば Error を投げる", async () => {
    stubPush(fakeSubscription({ getKey: () => null }));
    await expect(subscribeBrowserPush(VAPID)).rejects.toThrow("p256dh");
  });
});

describe("WebAuthn", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("ブラウザが資格情報を返さなければ NotAllowedError を投げる", async () => {
    Object.defineProperty(navigator, "credentials", {
      configurable: true,
      value: { create: vi.fn(async () => null), get: vi.fn(async () => null) },
    });
    const options = { challenge: "AA", user: { id: "AA", name: "u", displayName: "u" }, rp: { name: "r" }, pubKeyCredParams: [] };
    await expect(createPasskey(options)).rejects.toMatchObject({ name: "NotAllowedError" });
    await expect(getPasskey({ challenge: "AA" })).rejects.toMatchObject({ name: "NotAllowedError" });
  });
});
