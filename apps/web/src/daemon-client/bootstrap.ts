import type { NexumBootstrapConfig } from "@nexum/rpc-types";

export type BootstrapLoader = (refresh: boolean) => Promise<NexumBootstrapConfig | null>;

/**
 * デーモン接続設定を同期解決する。
 *
 * デスクトップシェルが注入した `window.__NEXUM_BOOTSTRAP__` を優先し、
 * なければ `VITE_NEXUM_*` 環境変数の 3 値がすべて揃った場合だけ採用する。
 * どちらもなければ `null`（未設定または非同期解決待ち）を返す。
 */
export function resolveBootstrap(): NexumBootstrapConfig | null {
  if (window.__NEXUM_BOOTSTRAP__) return window.__NEXUM_BOOTSTRAP__;
  const {
    VITE_NEXUM_DAEMON_HTTP_URL: httpUrl,
    VITE_NEXUM_DAEMON_WS_URL: wsUrl,
    VITE_NEXUM_AUTH_TOKEN: token,
  } = import.meta.env;
  if (!httpUrl || !wsUrl || !token) return null;
  return { daemon_http_url: httpUrl, daemon_ws_url: wsUrl, auth_token: token };
}

/**
 * Tauri デスクトップシェル向け非同期ブートストラップローダを生成する。
 *
 * 同期注入がまだ `null` の場合、生成時点で即座に初回 IPC（`refresh: false`）を先行開始し、
 * React マウントと並列にブートストラップ解決を進める。
 */
export function createDesktopBootstrapLoader(): BootstrapLoader | undefined {
  const getter = window.__NEXUM_GET_BOOTSTRAP__;
  if (typeof getter !== "function") return undefined;

  let prefetched: Promise<NexumBootstrapConfig | null> | null = window.__NEXUM_BOOTSTRAP__
    ? null
    : getter({ refresh: false });
  if (prefetched) {
    // 消費前に reject されても unhandledrejection を発生させない（呼び出し側には元の Promise を返す）。
    void prefetched.catch(() => {});
  }

  return (refresh: boolean) => {
    if (!refresh && prefetched) {
      const pending = prefetched;
      prefetched = null;
      return pending;
    }
    return getter({ refresh });
  };
}
