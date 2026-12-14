/// <reference types="vite/client" />
import type { NexumBootstrapConfig } from "@nexum/rpc-types";

declare global {
  interface ImportMetaEnv {
    readonly VITE_NEXUM_DAEMON_HTTP_URL?: string;
    readonly VITE_NEXUM_DAEMON_WS_URL?: string;
    readonly VITE_NEXUM_AUTH_TOKEN?: string;
  }

  /** デスクトップアップデータの進行段階（Rust `UpdaterPhase` の snake_case 直列化と一致）。 */
  type UpdaterPhase =
    | "disabled"
    | "idle"
    | "checking"
    | "up_to_date"
    | "available"
    | "downloading"
    | "verifying"
    | "shutting_down_daemon"
    | "installing"
    | "restarting"
    | "error";

  /** デスクトップシェルが WebView へ渡すアップデータ状態（Rust `UpdaterStateSnapshot` の camelCase 直列化と一致）。 */
  interface UpdaterStateSnapshot {
    enabled: boolean;
    canAutoInstall: boolean;
    status: UpdaterPhase;
    currentVersion: string;
    availableVersion: string | null;
    releaseNotes: string | null;
    pubDate: string | null;
    downloadedBytes: number;
    totalBytes: number | null;
    errorMessage: string | null;
    checkedAtEpochMs: number | null;
  }

  /** デスクトップシェルが注入するアップデータブリッジ。各操作は完了時点のスナップショットを返す。 */
  interface NexumUpdaterBridge {
    getState(): Promise<UpdaterStateSnapshot>;
    /** 更新を確認する。`silent` ならシェル側でも失敗を状態へ反映しない（未対応のシェルは引数を無視する）。 */
    check(opts?: { silent?: boolean }): Promise<UpdaterStateSnapshot>;
    downloadAndInstall(): Promise<UpdaterStateSnapshot>;
    /** 状態変化の購読。解除関数を返す。 */
    onStateChange(cb: (snapshot: UpdaterStateSnapshot) => void): () => void;
  }

  /** デスクトップウィンドウ `×` 閉鎖時の動作設定。 */
  type DesktopCloseBehavior = "ask" | "tray" | "quit_app" | "quit_all";

  /** デスクトップウィンドウ `×` 閉鎖時の即時実行アクション。 */
  type DesktopCloseAction = "tray" | "quit_app" | "quit_all";

  /** デスクトップウィンドウ閉鎖設定のスナップショット。 */
  interface DesktopCloseBehaviorSnapshot {
    behavior: DesktopCloseBehavior;
  }

  /** デスクトップシェルが注入するウィンドウ閉鎖制御ブリッジ。 */
  interface NexumCloseBridge {
    getBehavior(): Promise<DesktopCloseBehaviorSnapshot>;
    setBehavior(behavior: DesktopCloseBehavior): Promise<DesktopCloseBehaviorSnapshot>;
    executeAction(opts: { action: DesktopCloseAction; remember?: boolean }): Promise<void>;
    onCloseRequested(cb: () => void): () => void;
  }

  /** デスクトップシェルが注入するカスタム統合タイトルバー制御ブリッジ。 */
  interface NexumWindowBridge {
    minimize(): Promise<void>;
    toggleMaximize(): Promise<void>;
    isMaximized(): Promise<boolean>;
    startDragging(): Promise<void>;
    requestClose(): Promise<void>;
    platform: "windows" | "macos" | "linux";
    /** OS 標準のタイトルバーを隠し、トップバーをタイトルバーとして使う場合に `true`。 */
    customTitlebar?: boolean;
    onMaximizeChanged(cb: (maximized: boolean) => void): () => void;
  }

  /** Tauri v2 WebView ランタイムが注入する IPC ブリッジ。`this` を参照し得るためメソッドとして呼ぶ。 */
  interface TauriInternals {
    invoke<T = unknown>(cmd: string, args?: Record<string, unknown>): Promise<T>;
  }

  interface Window {
    /** Tauri v2 WebView ランタイムが注入する IPC ブリッジ（ブラウザ・PWA では未定義）。 */
    __TAURI_INTERNALS__?: TauriInternals;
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
    /** デスクトップシェルだけが注入するアップデータブリッジ（ブラウザ・PWA では未定義）。 */
    __NEXUM_UPDATER__?: NexumUpdaterBridge;
    /** デスクトップシェルだけが注入するウィンドウ閉鎖制御ブリッジ（ブラウザ・PWA では未定義）。 */
    __NEXUM_CLOSE__?: NexumCloseBridge;
    /** デスクトップシェルだけが注入するカスタム統合タイトルバー制御ブリッジ（ブラウザ・PWA では未定義）。 */
    __NEXUM_WINDOW__?: NexumWindowBridge;
  }
}
