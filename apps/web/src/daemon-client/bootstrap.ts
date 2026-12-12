import type { NexumBootstrapConfig } from "@nexum/rpc-types";

/**
 * デーモン接続設定を解決する。
 *
 * デスクトップシェルが注入した `window.__NEXUM_BOOTSTRAP__` を優先し、
 * なければ `VITE_NEXUM_*` 環境変数の 3 値がすべて揃った場合だけ採用する。
 * どちらもなければ `null`（未設定）を返す。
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
