import { afterEach, describe, expect, it, vi } from "vitest";
import { OPEN_ATTENTION_MESSAGE, subscribeOpenAttention, takeAttentionDeepLink } from "./deep-link";

describe("deep-link", () => {
  afterEach(() => {
    history.replaceState(null, "", "/");
    vi.unstubAllGlobals();
  });

  it("?view=triage&attention=<id> を取り出し、他のクエリを残して URL から取り除く", () => {
    history.replaceState(null, "", "/?view=triage&attention=a%201&lang=en");
    expect(takeAttentionDeepLink()).toBe("a 1");
    expect(window.location.search).toBe("?lang=en");
    expect(takeAttentionDeepLink()).toBeNull();
  });

  it("Service Worker の nexum:open-attention だけを通知し、解除後は通知しない", () => {
    const container = new EventTarget();
    vi.stubGlobal("navigator", { serviceWorker: container });
    const onOpen = vi.fn();
    const unsubscribe = subscribeOpenAttention(onOpen);

    container.dispatchEvent(new MessageEvent("message", { data: { type: "other", attentionId: "x" } }));
    container.dispatchEvent(new MessageEvent("message", { data: { type: OPEN_ATTENTION_MESSAGE, attentionId: "a1" } }));
    unsubscribe();
    container.dispatchEvent(new MessageEvent("message", { data: { type: OPEN_ATTENTION_MESSAGE, attentionId: "a2" } }));
    expect(onOpen.mock.calls).toEqual([["a1"]]);
  });
});
