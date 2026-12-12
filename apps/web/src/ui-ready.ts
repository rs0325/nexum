let notified = false;

/** 初回描画完了を 1 回だけ記録し、デスクトップシェルへ通知する。 */
export function notifyUiReady(): void {
  if (notified) return;
  notified = true;
  performance.mark("nexum:ui-ready");
  window.__NEXUM_ON_UI_READY__?.({ uiReadyEpochMs: Date.now() });
}

/** Warm 再表示の次フレーム描画完了を記録し、デスクトップシェルへ通知する。 */
export function notifyWarmReady(reopenSeq: number): void {
  performance.mark("nexum:warm-ready");
  window.__NEXUM_REPORT_WARM_READY__?.({ reopenSeq, warmReadyEpochMs: Date.now() });
}

/** テスト専用の通知状態リセット。 */
export function resetUiReadyForTest(): void {
  notified = false;
}
