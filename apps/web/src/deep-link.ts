/** Service Worker が通知クリック時に既存ウィンドウへ送るメッセージ種別（`public/sw.js` と一致させる）。 */
export const OPEN_ATTENTION_MESSAGE = "nexum:open-attention";

/** `?view=triage&attention=<id>` の要対応 ID を取り出し、その 2 つのクエリを URL から取り除く。 */
export function takeAttentionDeepLink(): string | null {
  const url = new URL(window.location.href);
  const attentionId = url.searchParams.get("view") === "triage" ? url.searchParams.get("attention") : null;
  if (!attentionId) return null;
  url.searchParams.delete("view");
  url.searchParams.delete("attention");
  history.replaceState(null, "", url.pathname + url.search + url.hash);
  return attentionId;
}

/** Service Worker からの要対応ディープリンクを購読する。Service Worker 非対応環境では何もしない。 */
export function subscribeOpenAttention(onOpen: (attentionId: string) => void): () => void {
  const container = navigator.serviceWorker;
  if (!container) return () => {};
  const listener = (event: MessageEvent) => {
    const data = event.data as { type?: unknown; attentionId?: unknown } | null;
    if (data?.type === OPEN_ATTENTION_MESSAGE && typeof data.attentionId === "string" && data.attentionId) {
      onOpen(data.attentionId);
    }
  };
  container.addEventListener("message", listener);
  return () => container.removeEventListener("message", listener);
}
