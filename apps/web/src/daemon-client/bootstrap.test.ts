import { afterEach, describe, expect, it, vi } from "vitest";
import { createDesktopBootstrapLoader, createSameOriginBootstrapLoader, resolveBootstrap } from "./bootstrap";

describe("resolveBootstrap", () => {
  afterEach(() => {
    delete window.__NEXUM_BOOTSTRAP__;
    delete window.__NEXUM_GET_BOOTSTRAP__;
    vi.unstubAllEnvs();
  });

  it("デスクトップシェルの注入値を最優先する", () => {
    vi.stubEnv("VITE_NEXUM_DAEMON_HTTP_URL", "http://env");
    const injected = { daemon_http_url: "http://shell", daemon_ws_url: "ws://shell/ws", auth_token: "t" };
    window.__NEXUM_BOOTSTRAP__ = injected;
    expect(resolveBootstrap()).toBe(injected);
  });

  it("環境変数が 3 つ揃えば採用する", () => {
    vi.stubEnv("VITE_NEXUM_DAEMON_HTTP_URL", "http://127.0.0.1:1");
    vi.stubEnv("VITE_NEXUM_DAEMON_WS_URL", "ws://127.0.0.1:1/ws");
    vi.stubEnv("VITE_NEXUM_AUTH_TOKEN", "secret");
    expect(resolveBootstrap()).toEqual({
      daemon_http_url: "http://127.0.0.1:1",
      daemon_ws_url: "ws://127.0.0.1:1/ws",
      auth_token: "secret",
    });
  });

  it("どれか欠ければ未設定として null を返す", () => {
    vi.stubEnv("VITE_NEXUM_DAEMON_HTTP_URL", "http://127.0.0.1:1");
    vi.stubEnv("VITE_NEXUM_DAEMON_WS_URL", "");
    expect(resolveBootstrap()).toBeNull();
  });

  it("createDesktopBootstrapLoader は未注入時に初回 IPC を先行開始し refresh 時は再取得する", async () => {
    expect(createDesktopBootstrapLoader()).toBeUndefined();

    const first = { daemon_http_url: "http://127.0.0.1:1", daemon_ws_url: "ws://127.0.0.1:1/ws", auth_token: "tok1" };
    const second = { daemon_http_url: "http://127.0.0.1:2", daemon_ws_url: "ws://127.0.0.1:2/ws", auth_token: "tok2" };
    const getter = vi.fn(async (opts?: { refresh?: boolean }) => (opts?.refresh ? second : first));
    window.__NEXUM_BOOTSTRAP__ = null;
    window.__NEXUM_GET_BOOTSTRAP__ = getter;

    const loader = createDesktopBootstrapLoader();
    expect(loader).toBeDefined();
    expect(getter).toHaveBeenCalledTimes(1);
    expect(getter).toHaveBeenCalledWith({ refresh: false });

    // 先行開始した Promise をそのまま消費する
    await expect(loader!(false)).resolves.toEqual(first);
    expect(getter).toHaveBeenCalledTimes(1);

    // refresh: true で最新設定を再取得する
    await expect(loader!(true)).resolves.toEqual(second);
    expect(getter).toHaveBeenCalledTimes(2);
    expect(getter).toHaveBeenLastCalledWith({ refresh: true });
  });

  it("createDesktopBootstrapLoader の先行 Promise が reject されても消費時に元エラーを返す", async () => {
    const getter = vi.fn(async () => {
      throw new Error("prefetch failed");
    });
    window.__NEXUM_BOOTSTRAP__ = null;
    window.__NEXUM_GET_BOOTSTRAP__ = getter;

    const loader = createDesktopBootstrapLoader();
    expect(loader).toBeDefined();
    await Promise.resolve();
    await expect(loader!(false)).rejects.toThrow("prefetch failed");
  });
});

describe("createSameOriginBootstrapLoader", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("有効な RemoteAuthStatusResponse のみ同一オリジン接続設定として採用する", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => ({
        ok: true,
        json: async () => ({
          authenticated: false,
          auth_mode: "unauthenticated",
          has_registered_passkeys: true,
        }),
      })),
    );
    const loader = createSameOriginBootstrapLoader();
    const cfg = await loader(false);
    expect(cfg).toEqual({
      daemon_http_url: window.location.origin,
      daemon_ws_url: `${window.location.protocol === "https:" ? "wss:" : "ws:"}//${window.location.host}/ws`,
      auth_token: "",
    });
  });

  it("has_registered_passkeys 欠落や不正 auth_mode の別アプリ応答は null を返す", async () => {
    const cases = [
      { authenticated: true },
      { authenticated: false, auth_mode: "unauthenticated", has_registered_passkeys: "yes" },
      { authenticated: true, auth_mode: "other_app_session", has_registered_passkeys: false },
    ];
    for (const payload of cases) {
      vi.stubGlobal(
        "fetch",
        vi.fn(async () => ({
          ok: true,
          json: async () => payload,
        })),
      );
      const loader = createSameOriginBootstrapLoader();
      await expect(loader(false)).resolves.toBeNull();
    }
  });
});
