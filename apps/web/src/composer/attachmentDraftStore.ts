import { useEffect, useSyncExternalStore } from "react";
import type { PromptAttachmentInput } from "@nexum/rpc-types";
import { selectAnySession, type CoreStore, type QueuedPromptItem } from "../core-store";
import type { ComposerAttachmentItem } from "./AttachmentBar";

/** セッション単位の未送信添付ドラフトと参照レジストリ。 */
export interface SessionAttachmentDraft {
  items: ComposerAttachmentItem[];
  registry: ReadonlyMap<string, ComposerAttachmentItem>;
  attachError: string | null;
}

export type AttachmentRetainToken = symbol;

const EMPTY_REGISTRY: ReadonlyMap<string, ComposerAttachmentItem> = new Map();
const EMPTY_DRAFT: SessionAttachmentDraft = Object.freeze({
  items: [],
  registry: EMPTY_REGISTRY,
  attachError: null,
});

const draftsBySession = new Map<string, SessionAttachmentDraft>();
const inFlightBySession = new Map<string, Map<AttachmentRetainToken, ReadonlySet<string>>>();
const listeners = new Set<() => void>();
const boundStores = new Map<CoreStore, () => void>();

function notify(): void {
  for (const listener of listeners) {
    listener();
  }
}

function revokePreviewUrl(url: string | undefined): void {
  if (url && typeof URL !== "undefined" && typeof URL.revokeObjectURL === "function") {
    URL.revokeObjectURL(url);
  }
}

function lastPathSegment(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

function inputLookupKey(input: PromptAttachmentInput): string {
  return input.source === "staged" ? input.attachment_id : input.path;
}

function itemLookupKey(item: ComposerAttachmentItem): string | undefined {
  return item.stagedId ?? item.hostPath;
}

function collectReferencedQueueKeys(queuedPrompts: readonly QueuedPromptItem[] | undefined): Set<string> | null {
  if (!queuedPrompts || queuedPrompts.length === 0) return null;
  let keys: Set<string> | null = null;
  for (const entry of queuedPrompts) {
    if (!entry.attachments || entry.attachments.length === 0) continue;
    for (const input of entry.attachments) {
      keys ??= new Set<string>();
      keys.add(inputLookupKey(input));
    }
  }
  return keys;
}

function isRetainedInFlight(sessionId: string, itemId: string): boolean {
  const tokens = inFlightBySession.get(sessionId);
  if (!tokens) return false;
  for (const ids of tokens.values()) {
    if (ids.has(itemId)) return true;
  }
  return false;
}

function setSessionDraft(sessionId: string, next: SessionAttachmentDraft): void {
  if (next.items.length === 0 && next.registry.size === 0 && next.attachError === null) {
    if (draftsBySession.delete(sessionId)) {
      notify();
    }
    return;
  }
  draftsBySession.set(sessionId, next);
  notify();
}

function pruneUnreferencedRegistry(
  sessionId: string,
  items: ComposerAttachmentItem[],
  registry: ReadonlyMap<string, ComposerAttachmentItem>,
  queuedPrompts?: readonly QueuedPromptItem[],
): { registry: ReadonlyMap<string, ComposerAttachmentItem>; changed: boolean } {
  if (registry.size === 0) return { registry, changed: false };
  const activeItemIds = new Set(items.map((item) => item.id));
  const queuedKeys = collectReferencedQueueKeys(queuedPrompts);
  let nextRegistry: Map<string, ComposerAttachmentItem> | null = null;

  for (const [id, item] of registry) {
    const key = itemLookupKey(item);
    const keep =
      activeItemIds.has(id) ||
      isRetainedInFlight(sessionId, id) ||
      (key !== undefined && queuedKeys !== null && queuedKeys.has(key));
    if (!keep) {
      nextRegistry ??= new Map(registry);
      nextRegistry.delete(id);
      revokePreviewUrl(item.previewUrl);
    }
  }

  return nextRegistry ? { registry: nextRegistry, changed: true } : { registry, changed: false };
}

function reconcileSessionAttachments(
  sessionId: string,
  queuedPrompts?: readonly QueuedPromptItem[],
): void {
  const draft = draftsBySession.get(sessionId);
  if (!draft) return;
  const { registry, changed } = pruneUnreferencedRegistry(sessionId, draft.items, draft.registry, queuedPrompts);
  if (!changed) return;
  setSessionDraft(sessionId, {
    items: draft.items,
    registry,
    attachError: draft.attachError,
  });
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/**
 * `CoreStore` のセッション削除および待機キュー変化を監視し、未参照となったプレビュー URL を解放する。
 * パネルがアンマウントされている間のキュー消化・セッション削除にも追従するため、`CoreStore` 単位で 1 度だけ接続する。
 */
export function bindAttachmentDraftStore(store: CoreStore): void {
  if (boundStores.has(store)) return;
  const lastQueuedBySession = new Map<string, readonly QueuedPromptItem[] | undefined>();
  const unsubscribe = store.subscribe(() => {
    if (draftsBySession.size === 0 && inFlightBySession.size === 0) {
      if (lastQueuedBySession.size > 0) lastQueuedBySession.clear();
      return;
    }
    const state = store.getState();
    const canPruneDeleted = state.hydrated && state.connectionStatus !== "hydrating";
    const sessionIds = new Set<string>([...draftsBySession.keys(), ...inFlightBySession.keys()]);
    for (const sessionId of sessionIds) {
      if (canPruneDeleted && !selectAnySession(state, sessionId)) {
        lastQueuedBySession.delete(sessionId);
        deleteSessionAttachmentDraft(sessionId);
        continue;
      }
      const nextQueue = state.queuedPrompts[sessionId];
      if (lastQueuedBySession.get(sessionId) !== nextQueue) {
        lastQueuedBySession.set(sessionId, nextQueue);
        reconcileSessionAttachments(sessionId, nextQueue);
      }
    }
    for (const sessionId of lastQueuedBySession.keys()) {
      if (!sessionIds.has(sessionId)) lastQueuedBySession.delete(sessionId);
    }
  });
  boundStores.set(store, unsubscribe);
}

/** 指定セッションの現在の添付ドラフトスナップショットを取得する。 */
export function getSessionAttachmentDraft(sessionId: string): SessionAttachmentDraft {
  return draftsBySession.get(sessionId) ?? EMPTY_DRAFT;
}

/** 指定セッションに未送信の添付ドラフトが存在するか返す。 */
export function hasSessionAttachmentDraft(sessionId: string): boolean {
  return (draftsBySession.get(sessionId)?.items.length ?? 0) > 0;
}

/** 指定セッションの添付ドラフトを `useSyncExternalStore` で購読する。 */
export function useSessionAttachmentDraft(store: CoreStore, sessionId: string): SessionAttachmentDraft {
  useEffect(() => {
    bindAttachmentDraftStore(store);
  }, [store]);
  return useSyncExternalStore(
    subscribe,
    () => getSessionAttachmentDraft(sessionId),
    () => EMPTY_DRAFT,
  );
}

/** セッションの未送信ドラフトとレジストリへ添付項目を追加する。 */
export function addSessionAttachment(sessionId: string, item: ComposerAttachmentItem): void {
  const current = draftsBySession.get(sessionId) ?? EMPTY_DRAFT;
  const nextRegistry = new Map(current.registry);
  nextRegistry.set(item.id, item);
  setSessionDraft(sessionId, {
    items: [...current.items, item],
    registry: nextRegistry,
    attachError: current.attachError,
  });
}

/**
 * 既存の添付項目を `(sessionId, itemId)` で更新する。
 * 更新時点で個別削除済み・またはセッション削除済みの場合は再作成・復活させず破棄し、`false` を返す。
 */
export function updateSessionAttachment(
  sessionId: string,
  itemId: string,
  patch: Partial<ComposerAttachmentItem>,
  options?: { attachError?: string | null },
): boolean {
  const current = draftsBySession.get(sessionId);
  const existing = current?.registry.get(itemId);
  if (!current || !existing) {
    if (patch.previewUrl) revokePreviewUrl(patch.previewUrl);
    return false;
  }
  if (patch.previewUrl && existing.previewUrl && patch.previewUrl !== existing.previewUrl) {
    revokePreviewUrl(existing.previewUrl);
  }
  const updated: ComposerAttachmentItem = { ...existing, ...patch };
  const nextRegistry = new Map(current.registry);
  nextRegistry.set(itemId, updated);
  const nextItems = current.items.map((item) => (item.id === itemId ? updated : item));
  setSessionDraft(sessionId, {
    items: nextItems,
    registry: nextRegistry,
    attachError: options?.attachError !== undefined ? options.attachError : current.attachError,
  });
  return true;
}

/** セッションの添付エラー表示を更新する。 */
export function setSessionAttachError(sessionId: string, attachError: string | null): void {
  const current = draftsBySession.get(sessionId);
  if (!current) {
    if (attachError === null) return;
    setSessionDraft(sessionId, { items: [], registry: EMPTY_REGISTRY, attachError });
    return;
  }
  if (current.attachError === attachError) return;
  setSessionDraft(sessionId, {
    items: current.items,
    registry: current.registry,
    attachError,
  });
}

/** セッションの未送信ドラフトから指定添付を削除し、未参照となったプレビュー URL を解放する。 */
export function removeSessionAttachment(
  sessionId: string,
  itemId: string,
  queuedPrompts?: readonly QueuedPromptItem[],
): void {
  const current = draftsBySession.get(sessionId);
  if (!current) return;
  const nextItems = current.items.filter((entry) => entry.id !== itemId);
  const nextAttachError = nextItems.length === 0 ? null : current.attachError;
  const { registry } = pruneUnreferencedRegistry(sessionId, nextItems, current.registry, queuedPrompts);
  setSessionDraft(sessionId, {
    items: nextItems,
    registry,
    attachError: nextAttachError,
  });
}

/** 送信・キュー投入後に未送信ドラフトとエラーを空へ戻し、未参照のプレビュー URL を解放する。 */
export function clearSessionComposerAttachments(
  sessionId: string,
  queuedPrompts?: readonly QueuedPromptItem[],
): void {
  const current = draftsBySession.get(sessionId);
  if (!current) return;
  const { registry } = pruneUnreferencedRegistry(sessionId, [], current.registry, queuedPrompts);
  setSessionDraft(sessionId, {
    items: [],
    registry,
    attachError: null,
  });
}

/** キュー編集等で未送信ドラフトを置き換え、参照されなくなった旧ドラフトのプレビュー URL を解放する。 */
export function replaceSessionAttachments(
  sessionId: string,
  items: ComposerAttachmentItem[],
  queuedPrompts?: readonly QueuedPromptItem[],
): void {
  const current = draftsBySession.get(sessionId) ?? EMPTY_DRAFT;
  const nextRegistry = new Map(current.registry);
  for (const item of items) {
    if (!nextRegistry.has(item.id)) nextRegistry.set(item.id, item);
  }
  const { registry } = pruneUnreferencedRegistry(sessionId, items, nextRegistry, queuedPrompts);
  setSessionDraft(sessionId, {
    items,
    registry,
    attachError: current.attachError,
  });
}

/** 送信完了または失敗後の復元判断まで、対象添付のプレビュー URL 解放を保留するトークンを発行する。 */
export function retainSessionAttachments(
  sessionId: string,
  items: readonly ComposerAttachmentItem[],
): AttachmentRetainToken | null {
  if (items.length === 0) return null;
  const token: AttachmentRetainToken = Symbol("attachment-retain");
  let tokens = inFlightBySession.get(sessionId);
  if (!tokens) {
    tokens = new Map();
    inFlightBySession.set(sessionId, tokens);
  }
  tokens.set(token, new Set(items.map((item) => item.id)));
  return token;
}

/** 送信失敗時に、セッションが削除されていない場合のみ送信前の添付を未送信ドラフト先頭へ復元する。 */
export function restoreSessionAttachments(
  sessionId: string,
  token: AttachmentRetainToken | null,
  savedItems: readonly ComposerAttachmentItem[],
): void {
  if (savedItems.length === 0 || token === null) return;
  if (!inFlightBySession.get(sessionId)?.has(token)) return;
  const current = draftsBySession.get(sessionId) ?? EMPTY_DRAFT;
  const existingIds = new Set(current.items.map((item) => item.id));
  const nextItems = [...savedItems.filter((item) => !existingIds.has(item.id)), ...current.items];
  const nextRegistry = new Map(current.registry);
  for (const item of savedItems) {
    if (!nextRegistry.has(item.id)) nextRegistry.set(item.id, item);
  }
  setSessionDraft(sessionId, {
    items: nextItems,
    registry: nextRegistry,
    attachError: current.attachError,
  });
}

/** 送信中の一時保留トークンを解放し、未参照となったプレビュー URL を解放する。 */
export function releaseSessionAttachments(
  sessionId: string,
  token: AttachmentRetainToken | null,
  queuedPrompts?: readonly QueuedPromptItem[],
): void {
  if (token === null) return;
  const tokens = inFlightBySession.get(sessionId);
  if (!tokens) return;
  tokens.delete(token);
  if (tokens.size === 0) inFlightBySession.delete(sessionId);
  reconcileSessionAttachments(sessionId, queuedPrompts);
}

/** セッション削除時に全添付ドラフト・一時保留を破棄し、関連プレビュー URL をすべて解放する。 */
export function deleteSessionAttachmentDraft(sessionId: string): void {
  inFlightBySession.delete(sessionId);
  const current = draftsBySession.get(sessionId);
  if (!current) return;
  draftsBySession.delete(sessionId);
  for (const item of current.registry.values()) {
    revokePreviewUrl(item.previewUrl);
  }
  notify();
}

/** 送信済み・キュー内の添付を表示用の項目へ戻す。レジストリに無い添付はパス末尾を名前にする。 */
export function describeAttachmentInput(
  draft: SessionAttachmentDraft,
  input: PromptAttachmentInput,
): ComposerAttachmentItem {
  const key = inputLookupKey(input);
  for (const item of draft.registry.values()) {
    if (itemLookupKey(item) === key) return item;
  }
  return input.source === "staged"
    ? { id: key, kind: "binary_file", displayName: key, stagedId: key }
    : { id: key, kind: input.kind, displayName: lastPathSegment(key), hostPath: key };
}

/** テスト間でストア状態と `CoreStore` 購読を初期化する。 */
export function resetAttachmentDraftStoreForTests(): void {
  for (const unsubscribe of boundStores.values()) {
    unsubscribe();
  }
  boundStores.clear();
  inFlightBySession.clear();
  for (const draft of draftsBySession.values()) {
    for (const item of draft.registry.values()) {
      revokePreviewUrl(item.previewUrl);
    }
  }
  draftsBySession.clear();
  notify();
}
