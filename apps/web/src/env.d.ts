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

  /** 外部エディタ起動の厳格ホワイトリスト種別（Rust `EditorKind` の snake_case / 小文字識別子と一致）。 */
  type EditorKind = "vscode" | "intellij" | "cursor" | "zed";

  /** ホスト OS 上で検出された外部エディタ情報。 */
  interface DetectedEditorInfo {
    kind: EditorKind;
    displayName: string;
    available: boolean;
    shortcutHint?: string;
  }

  /** デスクトップネイティブ D&D で受け取った単一ドロップ項目メタデータ。 */
  interface DesktopDroppedEntry {
    path: string;
    name: string;
    isDirectory: boolean;
    byteLength?: number;
  }

  /** デスクトップネイティブ D&D イベントフェーズ。 */
  type DesktopFileDropPhase = "enter" | "over" | "drop" | "leave";

  /** デスクトップシェルから WebView へ配信される座標付きファイルドロップ通知。 */
  interface DesktopFileDropPayload {
    phase: DesktopFileDropPhase;
    /** 論理 CSS ピクセル X 座標（`leave` 時は省略）。 */
    x?: number;
    /** 論理 CSS ピクセル Y 座標（`leave` 時は省略）。 */
    y?: number;
    /** ドロップ対象項目一覧（`enter` / `drop` 時に付与）。 */
    items?: DesktopDroppedEntry[];
  }

  /** ドロップ許可証付きで読み取ったワークスペース外ファイル内容。 */
  interface DesktopDroppedFileContent {
    fileName: string;
    mimeType: string;
    byteLength: number;
    dataBase64: string;
  }

  interface DesktopFileScope {
    workspaceId: string;
    sessionId?: string;
    path: string;
  }

  /** デスクトップシェルが注入する外部エディタ・エクスプローラー・外部 URL 起動ブリッジ。 */
  interface NexumDesktopShellBridge {
    platform: "windows" | "macos" | "linux";
    detectEditors(): Promise<DetectedEditorInfo[]>;
    openFileWith(opts: {
      workspaceId: string;
      sessionId?: string;
      path: string;
      editor: EditorKind;
      line?: number;
      column?: number;
    }): Promise<void>;
    revealInExplorer(opts: {
      workspaceId: string;
      sessionId?: string;
      path: string;
    }): Promise<void>;
    openImageInViewer(opts: DesktopFileScope): Promise<void>;
    executeFile(opts: DesktopFileScope): Promise<void>;
    copyFileToClipboard(opts: DesktopFileScope): Promise<void>;
    getFileIcon?(pathOrName: string, isDirectory?: boolean): Promise<{
      mimeType: "image/png";
      dataBase64: string;
      width: number;
      height: number;
    } | null>;
    openExternalUrl(url: string): Promise<void>;
    openLocalHtmlInBrowser(opts: {
      workspaceId: string;
      sessionId?: string;
      path: string;
    }): Promise<void>;
    readDroppedFile(path: string): Promise<DesktopDroppedFileContent>;
  }

  /** デスクトップシェルが注入するネイティブ D&D 購読ブリッジ。 */
  interface NexumFileDropBridge {
    onDropEvent(cb: (payload: DesktopFileDropPayload) => void): () => void;
  }

  /** デスクトップ音声認識が利用不可な場合の理由識別子。 */
  type NexumSpeechUnavailableReason =
    | "unsupported_os"
    | "privacy_disabled"
    | "no_language_pack"
    | "no_microphone";

  /** デスクトップ音声認識の利用可否スナップショット。 */
  interface NexumSpeechStatus {
    available: boolean;
    backend: "windows_winrt" | "unavailable";
    reason?: NexumSpeechUnavailableReason;
  }

  /** デスクトップ音声認識の構造化エラーコード（生 HRESULT 等は露出しない）。 */
  type NexumSpeechErrorCode =
    | "privacy_disabled"
    | "no_microphone"
    | "recognizer_unavailable"
    | "cancelled";

  /** デスクトップ音声認識から WebView へ配信されるイベント。 */
  type NexumSpeechEvent =
    | { kind: "state"; listening: boolean }
    | { kind: "interim"; text: string }
    | { kind: "final"; text: string }
    | { kind: "error"; code: NexumSpeechErrorCode };

  /** デスクトップシェルが注入するネイティブ連続音声認識ブリッジ。 */
  interface NexumSpeechBridge {
    status(): Promise<NexumSpeechStatus>;
    start(lang?: string): Promise<void>;
    stop(): Promise<void>;
    onEvent(cb: (event: NexumSpeechEvent) => void): () => void;
  }

  /** ネイティブ統合ブラウザー子 WebView の論理ピクセル矩形。 */
  interface NexumBrowserBounds {
    x: number;
    y: number;
    width: number;
    height: number;
  }

  /** ネイティブ統合ブラウザー子 WebView から WebView へ配信されるイベント。 */
  type NexumBrowserEvent =
    | {
        kind: "navigated";
        url: string;
        canGoBack: boolean;
        canGoForward: boolean;
      }
    | {
        kind: "loading";
        loading: boolean;
        url?: string;
      }
    | {
        kind: "blocked";
        reason: "invalid_scheme" | "daemon_port_blocked" | "credentials_not_allowed";
      };

  /** デスクトップシェルが注入するネイティブ埋め込み統合ブラウザーブリッジ。 */
  interface NexumBrowserBridge {
    open(url: string, bounds: NexumBrowserBounds): Promise<void>;
    navigate(url: string): Promise<void>;
    setBounds(bounds: NexumBrowserBounds): Promise<void>;
    setVisible(visible: boolean): Promise<void>;
    goBack(): Promise<void>;
    goForward(): Promise<void>;
    reload(): Promise<void>;
    close(): Promise<void>;
    onEvent(cb: (event: NexumBrowserEvent) => void): () => void;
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
    /** デスクトップシェルだけが注入する外部エディタ・URL・エクスプローラー連携ブリッジ（ブラウザ・PWA では未定義）。 */
    __NEXUM_DESKTOP_SHELL__?: NexumDesktopShellBridge;
    /** デスクトップシェルだけが注入するネイティブファイル D&D ブリッジ（ブラウザ・PWA では未定義）。 */
    __NEXUM_FILE_DROP__?: NexumFileDropBridge;
    /** デスクトップシェル内部から WebView へファイル D&D イベントをプッシュするディスパッチャ。 */
    __NEXUM_TRIGGER_FILE_DROP__?: (payload: DesktopFileDropPayload) => void;
    /** デスクトップシェルだけが注入するネイティブ音声認識ブリッジ（ブラウザ・PWA では未定義）。 */
    __NEXUM_SPEECH__?: NexumSpeechBridge;
    /** デスクトップシェル内部から WebView へ音声認識イベントをプッシュするディスパッチャ。 */
    __NEXUM_TRIGGER_SPEECH_EVENT__?: (event: NexumSpeechEvent) => void;
    /** デスクトップシェルだけが注入するネイティブ統合ブラウザーブリッジ（ブラウザ・PWA では未定義）。 */
    __NEXUM_BROWSER__?: NexumBrowserBridge;
    /** デスクトップシェル内部から WebView へ統合ブラウザーイベントをプッシュするディスパッチャ。 */
    __NEXUM_TRIGGER_BROWSER_EVENT__?: (event: NexumBrowserEvent) => void;
  }
}
