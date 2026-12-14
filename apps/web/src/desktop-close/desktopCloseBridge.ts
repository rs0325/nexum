/**
 * デスクトップシェルが注入する `window.__NEXUM_CLOSE__` の薄いラッパー。
 * ブリッジのないブラウザ・PWA では何もせず、取得系は `null` を返す。
 */

function bridge(): NexumCloseBridge | undefined {
  return typeof window === "undefined" ? undefined : window.__NEXUM_CLOSE__;
}

export function isDesktopCloseSupported(): boolean {
  return bridge() !== undefined;
}

export async function getCloseBehavior(): Promise<DesktopCloseBehavior | null> {
  const close = bridge();
  return close ? (await close.getBehavior()).behavior : null;
}

export async function setCloseBehavior(behavior: DesktopCloseBehavior): Promise<DesktopCloseBehavior | null> {
  const close = bridge();
  return close ? (await close.setBehavior(behavior)).behavior : null;
}

/** 閉じ方を実行する。`remember` なら同じ動作を次回以降の既定として保存させる。 */
export async function executeCloseAction(action: DesktopCloseAction, remember = false): Promise<void> {
  await bridge()?.executeAction({ action, remember });
}

/** ウィンドウ `×` 押下の通知を購読する。解除関数を返す。 */
export function subscribeCloseRequested(callback: () => void): () => void {
  return bridge()?.onCloseRequested(callback) ?? (() => {});
}
