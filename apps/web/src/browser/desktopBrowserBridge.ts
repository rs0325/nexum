import { getOpenViewsState, subscribeOpenViews, type OpenViewsState } from "../open-views/openViewsStore";

/** デスクトップシェルがネイティブ統合ブラウザー子 WebView ブリッジを注入しているか。 */
export function isNativeBrowserAvailable(): boolean {
  return typeof window !== "undefined" && window.__NEXUM_BROWSER__ !== undefined;
}

let activeMountSlot: symbol | null = null;

/** ブリッジ不在時（アンマウント中にシェルが解放された等）は何もせず解決する。 */
function withBridge(run: (bridge: NexumBrowserBridge) => Promise<void>): Promise<void> {
  const bridge = window.__NEXUM_BROWSER__;
  return bridge ? run(bridge) : Promise.resolve();
}

/** 現在前面でネイティブ子 WebView を占有するモーダルインスタンスの世代トークンを発行する。 */
export function claimNativeBrowserSlot(): symbol {
  const token = Symbol("native-browser-slot");
  activeMountSlot = token;
  return token;
}

/** ネイティブ子 WebView 操作の非同期ラッパー。`open` は生成済みなら再利用して URL・矩形を差し替え表示する前提。 */
export const nativeBrowser = {
  open: (url: string, bounds: NexumBrowserBounds) => withBridge((bridge) => bridge.open(url, bounds)),
  navigate: (url: string) => withBridge((bridge) => bridge.navigate(url)),
  /** 非表示・未レイアウト時の 0x0 矩形はネイティブ側へ送らない。 */
  setBounds: (bounds: NexumBrowserBounds) =>
    bounds.width > 0 && bounds.height > 0 ? withBridge((bridge) => bridge.setBounds(bounds)) : Promise.resolve(),
  setVisible: (visible: boolean) => withBridge((bridge) => bridge.setVisible(visible)),
  goBack: () => withBridge((bridge) => bridge.goBack()),
  goForward: () => withBridge((bridge) => bridge.goForward()),
  reload: () => withBridge((bridge) => bridge.reload()),
  close: () => withBridge((bridge) => bridge.close()),
};

/**
 * シェルが `__NEXUM_TRIGGER_BROWSER_EVENT__` 経由でプッシュするナビゲーション・読込・遮断イベントを購読する。
 * 戻り値は購読解除関数。
 */
export function subscribeNativeBrowserEvents(cb: (event: NexumBrowserEvent) => void): () => void {
  return window.__NEXUM_BROWSER__?.onEvent(cb) ?? (() => {});
}

/** 要素のビューポート内論理ピクセル矩形。 */
export function elementBounds(element: Element): NexumBrowserBounds {
  const rect = element.getBoundingClientRect();
  return {
    x: Math.round(rect.left),
    y: Math.round(rect.top),
    width: Math.max(0, Math.round(rect.width)),
    height: Math.max(0, Math.round(rect.height)),
  };
}

/**
 * ネイティブ子 WebView を表示から外す。外部 URL のブラウザービューがまだ開いていれば状態を保ったまま隠し、
 * 残っていなければ破棄する。新しいモーダル世代へ引き継がれた後の旧世代呼び出しは無視する。
 */
export function releaseNativeBrowser(slot?: symbol): Promise<void> {
  if (slot !== undefined && activeMountSlot !== null && activeMountSlot !== slot) return Promise.resolve();
  if (slot !== undefined && activeMountSlot === slot) activeMountSlot = null;
  return hasUrlBrowserViews(getOpenViewsState()) ? nativeBrowser.setVisible(false) : nativeBrowser.close();
}

function hasUrlBrowserViews(state: OpenViewsState): boolean {
  return state.views.some((view) => view.kind === "browser" && view.source.kind === "url");
}

// 最小化中やファイルビュー表示中（モーダル非マウント）に右ペイン等どの経路から最後の外部 URL ビューを閉じても、
// 隠したままの子 WebView を破棄する。子 WebView はこのモジュールを読み込むモーダル経由でしか生成されない。
let hadUrlViews = hasUrlBrowserViews(getOpenViewsState());
subscribeOpenViews(() => {
  const has = hasUrlBrowserViews(getOpenViewsState());
  if (hadUrlViews && !has) void nativeBrowser.close().catch(() => {});
  hadUrlViews = has;
});
