/// <reference types="vite/client" />
import type { NexumBootstrapConfig } from "@nexum/rpc-types";

declare global {
  interface ImportMetaEnv {
    readonly VITE_NEXUM_DAEMON_HTTP_URL?: string;
    readonly VITE_NEXUM_DAEMON_WS_URL?: string;
    readonly VITE_NEXUM_AUTH_TOKEN?: string;
  }

  interface Window {
    /** デスクトップシェルが初期化前に注入する接続設定。 */
    __NEXUM_BOOTSTRAP__?: NexumBootstrapConfig;
    /** デスクトップシェルが起動計測に使う初回描画完了通知。 */
    __NEXUM_ON_UI_READY__?: (payload: { uiReadyEpochMs: number }) => void;
  }
}
