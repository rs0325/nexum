/// <reference types="vite/client" />
import type { NexumBootstrapConfig } from "@nexum/rpc-types";

declare global {
  interface ImportMetaEnv {
    readonly VITE_NEXUM_DAEMON_HTTP_URL?: string;
    readonly VITE_NEXUM_DAEMON_WS_URL?: string;
    readonly VITE_NEXUM_AUTH_TOKEN?: string;
  }

  interface Window {
    /** デスクトップシェルが初期化前に注入する接続設定（非同期解決待ちの間は null）。 */
    __NEXUM_BOOTSTRAP__?: NexumBootstrapConfig | null;
    /** デスクトップシェルから最新のブートストラップ設定を非同期取得するブリッジ。 */
    __NEXUM_GET_BOOTSTRAP__?: (opts?: { refresh?: boolean }) => Promise<NexumBootstrapConfig | null>;
    /** デスクトップシェルが起動計測に使う初回描画完了通知。 */
    __NEXUM_ON_UI_READY__?: (payload: { uiReadyEpochMs: number }) => void;
    /** Stage 1 からの Warm 再表示イベント購読ブリッジ（解除関数を返す）。 */
    __NEXUM_ON_WARM_SHOWN__?: (cb: (detail: { reopenSeq: number; hiddenBench?: boolean }) => void) => () => void;
    /** Warm 再表示の次フレーム描画完了をデスクトップシェルへ通知するブリッジ。 */
    __NEXUM_REPORT_WARM_READY__?: (detail: { reopenSeq: number; warmReadyEpochMs: number }) => void;
  }
}
