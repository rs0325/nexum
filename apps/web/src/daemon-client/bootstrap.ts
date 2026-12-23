import type { NexumBootstrapConfig, RemoteAuthStatusResponse } from "@nexum/rpc-types";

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

/** 同一オリジン Cookie 認証で接続する設定か（トークンを持たない）。 */
export function isCookieMode(config: NexumBootstrapConfig | null): boolean {
  return config?.auth_token === "";
}

/**
 * `nexumd` が配信する PWA 向けのブートストラップローダを生成する。
 *
 * `GET /api/auth/status` が状態 JSON を返した場合だけ同一オリジンの Cookie 認証設定（空トークン）を返し、
 * それ以外の応答（開発サーバーの SPA フォールバックなど）は `null` を返す。通信失敗は例外のまま伝える。
 */
export function createSameOriginBootstrapLoader(): BootstrapLoader {
  return async () => {
    const res = await fetch("/api/auth/status", { credentials: "same-origin" });
    if (!res.ok) return null;
    const status = (await res.json().catch(() => null)) as RemoteAuthStatusResponse | null;
    if (
      typeof status?.authenticated !== "boolean" ||
      typeof status.has_registered_passkeys !== "boolean" ||
      (status.auth_mode !== "loopback_token" &&
        status.auth_mode !== "remote_passkey" &&
        status.auth_mode !== "unauthenticated")
    ) {
      return null;
    }
    const { origin, protocol, host } = window.location;
    return {
      daemon_http_url: origin,
      daemon_ws_url: `${protocol === "https:" ? "wss:" : "ws:"}//${host}/ws`,
      auth_token: "",
    };
  };
}

/**
 * URL フラグメントの `#pair=<token>` を取り出し、URL とブラウザ履歴から即座に消去する。
 *
 * トークンが無ければ URL を変更せず `null` を返す。不正なパーセントエンコードは URL を消去した上で `null` を返す。
 */
export function takePairingToken(): string | null {
  const match = /^#pair=([^&]+)/.exec(window.location.hash);
  if (!match) return null;
  history.replaceState(null, "", window.location.pathname + window.location.search);
  try {
    return decodeURIComponent(match[1]);
  } catch {
    return null;
  }
}
