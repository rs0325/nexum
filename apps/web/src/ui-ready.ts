let notified = false;

/** 初回描画完了を 1 回だけ記録し、デスクトップシェルへ通知する。 */
export function notifyUiReady(): void {
  if (notified) return;
  notified = true;
  performance.mark("nexum:ui-ready");
  window.__NEXUM_ON_UI_READY__?.({ uiReadyEpochMs: Date.now() });
}
