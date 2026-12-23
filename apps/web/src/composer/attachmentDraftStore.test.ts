import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SessionSummary } from "@nexum/rpc-types";
import { CoreStore } from "../core-store";
import type { RpcCaller } from "../daemon-client";
import type { ComposerAttachmentItem } from "./AttachmentBar";
import {
  addSessionAttachment,
  bindAttachmentDraftStore,
  clearSessionComposerAttachments,
  deleteSessionAttachmentDraft,
  getSessionAttachmentDraft,
  hasSessionAttachmentDraft,
  releaseSessionAttachments,
  removeSessionAttachment,
  replaceSessionAttachments,
  resetAttachmentDraftStoreForTests,
  restoreSessionAttachments,
  retainSessionAttachments,
  updateSessionAttachment,
} from "./attachmentDraftStore";

function imageItem(id: string, previewUrl: string, overrides: Partial<ComposerAttachmentItem> = {}): ComposerAttachmentItem {
  return {
    id,
    kind: "image",
    displayName: `${id}.png`,
    mimeType: "image/png",
    previewUrl,
    staging: true,
    ...overrides,
  };
}

function makeSession(sessionId: string): SessionSummary {
  return {
    session_id: sessionId,
    workspace_id: "w1",
    driver_id: "claude-cli",
    title: `Chat ${sessionId}`,
    status: "idle",
    target: { kind: "local", working_dir: "/w" },
    sort_order: 0,
    project_sort_order: 0,
    created_at_ms: 1,
    updated_at_ms: 1,
  };
}

async function createHydratedStore(sessions: SessionSummary[]): Promise<CoreStore> {
  const rpc = (async (method: string) => {
    switch (method) {
      case "workspace.list":
        return {
          workspaces: [{ workspace_id: "w1", name: "repo", root_path: "/w", is_git_repo: false, is_scratch: false, sort_order: 0 }],
        };
      case "driver.list":
        return { drivers: [] };
      case "session.list":
        return { sessions };
      case "pty.list":
        return { ptys: [] };
      case "attention.list":
        return { items: [] };
      case "project.list":
        return { projects: [] };
      case "peer_group.status":
        throw new Error("unsupported");
      default:
        return {};
    }
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({
    seq_id: 1,
    timestamp_ms: 1,
    event: { type: "connected", server_version: "0.2", current_seq_id: 1 },
  });
  await vi.waitFor(() => expect(store.getState().hydrated).toBe(true));
  return store;
}

describe("attachmentDraftStore", () => {
  let revokeSpy: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    revokeSpy = vi.fn();
    vi.stubGlobal("URL", Object.assign(URL, { revokeObjectURL: revokeSpy }));
  });

  afterEach(() => {
    resetAttachmentDraftStoreForTests();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("セッション単位でドラフトを隔離し、個別削除で未参照の previewUrl を解放する", () => {
    addSessionAttachment("s1", imageItem("a1", "blob:s1-a1", { staging: false, stagedId: "att-1" }));
    addSessionAttachment("s2", imageItem("a2", "blob:s2-a2", { staging: false, stagedId: "att-2" }));

    expect(getSessionAttachmentDraft("s1").items.map((item) => item.id)).toEqual(["a1"]);
    expect(getSessionAttachmentDraft("s2").items.map((item) => item.id)).toEqual(["a2"]);

    removeSessionAttachment("s1", "a1");
    expect(getSessionAttachmentDraft("s1").items).toEqual([]);
    expect(getSessionAttachmentDraft("s1").registry.size).toBe(0);
    expect(revokeSpy).toHaveBeenCalledTimes(1);
    expect(revokeSpy).toHaveBeenCalledWith("blob:s1-a1");
    expect(getSessionAttachmentDraft("s2").items.map((item) => item.id)).toEqual(["a2"]);
  });

  it("ステージング中に個別削除またはセッション削除された項目は後発更新で復活させず破棄する", () => {
    addSessionAttachment("s1", imageItem("a1", "blob:s1-a1"));
    removeSessionAttachment("s1", "a1");
    expect(revokeSpy).toHaveBeenCalledWith("blob:s1-a1");
    revokeSpy.mockClear();

    const updated = updateSessionAttachment(
      "s1",
      "a1",
      { staging: false, stagedId: "att-1", previewUrl: "blob:late" },
      { attachError: "failed" },
    );
    expect(updated).toBe(false);
    expect(getSessionAttachmentDraft("s1").items).toEqual([]);
    expect(getSessionAttachmentDraft("s1").attachError).toBeNull();
    expect(revokeSpy).toHaveBeenCalledWith("blob:late");

    revokeSpy.mockClear();
    addSessionAttachment("s2", imageItem("a2", "blob:s2-a2"));
    deleteSessionAttachmentDraft("s2");
    expect(revokeSpy).toHaveBeenCalledWith("blob:s2-a2");
    expect(updateSessionAttachment("s2", "a2", { staging: false, stagedId: "att-2" })).toBe(false);
    expect(getSessionAttachmentDraft("s2").items).toEqual([]);
  });

  it("送信中の一時保留・失敗復元・送信成功およびセッション削除時の解放を制御する", () => {
    const item = imageItem("a1", "blob:s1-a1", { staging: false, stagedId: "att-1" });
    addSessionAttachment("s1", item);

    // 送信開始: retain 中は clear しても revoke されない
    const token = retainSessionAttachments("s1", [item]);
    clearSessionComposerAttachments("s1");
    expect(getSessionAttachmentDraft("s1").items).toEqual([]);
    expect(revokeSpy).not.toHaveBeenCalled();

    // 送信失敗で復元した場合は release しても items 参照が残るため revoke されない
    restoreSessionAttachments("s1", token, [item]);
    releaseSessionAttachments("s1", token);
    expect(getSessionAttachmentDraft("s1").items.map((entry) => entry.id)).toEqual(["a1"]);
    expect(revokeSpy).not.toHaveBeenCalled();

    // 再送信成功: items にも queuedPrompts にも無い状態で release されると revoke される
    const token2 = retainSessionAttachments("s1", [item]);
    clearSessionComposerAttachments("s1");
    expect(revokeSpy).not.toHaveBeenCalled();
    releaseSessionAttachments("s1", token2);
    expect(revokeSpy).toHaveBeenCalledTimes(1);
    expect(revokeSpy).toHaveBeenCalledWith("blob:s1-a1");

    // 送信中にセッションが削除された場合は失敗時の復元でも復活しない
    revokeSpy.mockClear();
    const item2 = imageItem("a2", "blob:s1-a2", { staging: false, stagedId: "att-2" });
    addSessionAttachment("s1", item2);
    const token3 = retainSessionAttachments("s1", [item2]);
    clearSessionComposerAttachments("s1");
    deleteSessionAttachmentDraft("s1");
    expect(revokeSpy).toHaveBeenCalledWith("blob:s1-a2");
    restoreSessionAttachments("s1", token3, [item2]);
    releaseSessionAttachments("s1", token3);
    expect(getSessionAttachmentDraft("s1").items).toEqual([]);
  });

  it("CoreStore の待機キュー消化・取消および session_deleted に連動して未参照 previewUrl を解放する", async () => {
    const store = await createHydratedStore([makeSession("s1"), makeSession("s2")]);
    bindAttachmentDraftStore(store);

    const queuedImg = imageItem("a1", "blob:queued-1", { staging: false, stagedId: "att-1" });
    addSessionAttachment("s1", queuedImg);
    store.enqueuePrompt(
      "s1",
      { id: "q1", prompt: "あとで", attachments: [{ source: "staged", attachment_id: "att-1" }], createdAtMs: 1 },
      false,
    );
    clearSessionComposerAttachments("s1", store.getState().queuedPrompts.s1);
    expect(revokeSpy).not.toHaveBeenCalled();

    // キューからドラフトへ戻す（先に戻してからキュー削除）と previewUrl は維持される
    replaceSessionAttachments("s1", [queuedImg], store.getState().queuedPrompts.s1);
    store.removeQueuedPrompt("s1", "q1");
    expect(revokeSpy).not.toHaveBeenCalled();
    expect(getSessionAttachmentDraft("s1").items.map((item) => item.id)).toEqual(["a1"]);

    // 再度キューへ戻し、キューから取り消すと即座に revoke される
    store.enqueuePrompt(
      "s1",
      { id: "q2", prompt: "再投入", attachments: [{ source: "staged", attachment_id: "att-1" }], createdAtMs: 2 },
      false,
    );
    clearSessionComposerAttachments("s1", store.getState().queuedPrompts.s1);
    expect(revokeSpy).not.toHaveBeenCalled();
    store.removeQueuedPrompt("s1", "q2");
    expect(revokeSpy).toHaveBeenCalledTimes(1);
    expect(revokeSpy).toHaveBeenCalledWith("blob:queued-1");

    // セッション削除イベントで該当セッションのドラフトと previewUrl を破棄する
    revokeSpy.mockClear();
    addSessionAttachment("s2", imageItem("a2", "blob:s2-del", { staging: false, stagedId: "att-2" }));
    store.onEnvelope({
      seq_id: 2,
      timestamp_ms: 2,
      event: { type: "session_deleted", session_id: "s2", workspace_id: "w1" },
    });
    expect(getSessionAttachmentDraft("s2").items).toEqual([]);
    expect(revokeSpy).toHaveBeenCalledTimes(1);
    expect(revokeSpy).toHaveBeenCalledWith("blob:s2-del");
  });

  it("hasSessionAttachmentDraft で未送信添付ドラフトの有無を参照できる", () => {
    expect(hasSessionAttachmentDraft("s1")).toBe(false);
    addSessionAttachment("s1", imageItem("a1", "blob:s1-has", { staging: false, stagedId: "att-1" }));
    expect(hasSessionAttachmentDraft("s1")).toBe(true);
    expect(hasSessionAttachmentDraft("s2")).toBe(false);

    clearSessionComposerAttachments("s1");
    expect(hasSessionAttachmentDraft("s1")).toBe(false);
  });
});
