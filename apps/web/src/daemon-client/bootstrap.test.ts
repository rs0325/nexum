import { afterEach, describe, expect, it, vi } from "vitest";
import { resolveBootstrap } from "./bootstrap";

describe("resolveBootstrap", () => {
  afterEach(() => {
    delete window.__NEXUM_BOOTSTRAP__;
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
});
