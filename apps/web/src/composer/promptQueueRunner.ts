import { useSyncExternalStore } from "react";
import type { SessionSendTurnParams } from "@nexum/rpc-types";
import { DaemonRpcError } from "../daemon-client/http";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { selectAnySession, type CoreState, type CoreStore, type QueuedPromptItem } from "../core-store/coreStore";

const activeQueueItemByStore = new WeakMap<CoreStore, Map<string, string>>();
const activeQueueItemListeners = new Set<() => void>();

function notifyActiveQueueItem(): void {
  for (const listener of activeQueueItemListeners) {
    listener();
  }
}

function setActiveQueueItemId(store: CoreStore, sessionId: string, itemId: string | null): void {
  let bySession = activeQueueItemByStore.get(store);
  const current = bySession?.get(sessionId) ?? null;
  if (current === itemId) return;
  if (itemId === null) {
    bySession?.delete(sessionId);
  } else {
    if (!bySession) {
      bySession = new Map();
      activeQueueItemByStore.set(store, bySession);
    }
    bySession.set(sessionId, itemId);
  }
  notifyActiveQueueItem();
}

function subscribeActiveQueueItem(listener: () => void): () => void {
  activeQueueItemListeners.add(listener);
  return () => {
    activeQueueItemListeners.delete(listener);
  };
}

/** 指定セッションで待機キューランナーが現在送出中のキュー項目 ID を返す。 */
export function getActiveQueueItemId(store: CoreStore, sessionId: string): string | null {
  return activeQueueItemByStore.get(store)?.get(sessionId) ?? null;
}

/** 指定セッションの現在送出中キュー項目 ID を購読する。 */
export function useActiveQueueItemId(store: CoreStore, sessionId: string): string | null {
  return useSyncExternalStore(
    subscribeActiveQueueItem,
    () => getActiveQueueItemId(store, sessionId),
    () => null,
  );
}

/** `conflict` 応答時の指数バックオフ再試行間隔（最大 3 回）。 */
export const QUEUE_RETRY_DELAYS_MS = [250, 600, 1500] as const;

export interface PromptQueueRunner {
  /** セッションの待機キュー先頭を条件確認のうえ自動送出する。 */
  drainSession(sessionId: string, options?: DrainOptions): Promise<boolean>;
  /** 一時停止を解除し、送出可能な状態であれば先頭を送信する。 */
  resumeSession(sessionId: string): Promise<boolean>;
  /** セッション単位の排他ロック下で指定項目を送信する（「今すぐ反映」用）。 */
  sendItemExclusive(
    sessionId: string,
    itemId: string,
    prepare?: () => Promise<boolean>,
  ): Promise<boolean>;
  /** 購読と再試行タイマーをすべて解放する。 */
  dispose(): void;
}

interface DrainOptions {
  /** `session.status === "idle"` と最新ターン非実行を要求するか。既定は `true`。 */
  requireIdleStatus?: boolean;
  /** 実行中ステアリングのみを許可し、通常 `sendTurn` へフォールバックしないか。 */
  steerOnly?: boolean;
  /** 再試行回数（初回は `0`）。 */
  retryAttempt?: number;
  /** 再試行タイマー発火時に先頭項目の一致を確認するための ID。 */
  expectedHeadId?: string;
}

interface RetryTimerEntry {
  timer: ReturnType<typeof setTimeout>;
  itemId: string;
  attempt: number;
}

function buildSendOptions(
  item: QueuedPromptItem,
): Pick<SessionSendTurnParams, "attachments" | "reasoning_effort"> {
  return {
    ...(item.attachments && item.attachments.length > 0 ? { attachments: item.attachments } : {}),
    ...(item.reasoningEffort ? { reasoning_effort: item.reasoningEffort } : {}),
  };
}

function isConflictError(err: unknown): boolean {
  return err instanceof DaemonRpcError && err.rpcError.code === "conflict";
}

function isLatestTurnRunning(state: CoreState, sessionId: string): boolean {
  const timeline = state.sessionTurns[sessionId];
  if (!timeline) return false;
  for (let i = timeline.items.length - 1; i >= 0; i -= 1) {
    const item = timeline.items[i];
    if (item.type === "turn") {
      return timeline.turns[item.turnId]?.running === true;
    }
  }
  return false;
}

/** セッションのドライバーが実行中ステアリングに対応しているか（ローカル・ピア双方対応）。 */
export function sessionSupportsMidTurnSteer(state: CoreState, sessionId: string): boolean {
  const session = selectAnySession(state, sessionId);
  if (!session) return false;
  const peerRecord = state.peerSessions[sessionId];
  const drivers = peerRecord ? (state.peerDriversByPeer[peerRecord.peer_id] ?? []) : state.drivers;
  return drivers.some(
    (driver) =>
      driver.driver_id === session.driver_id && driver.capabilities.supports_mid_turn_steer === true,
  );
}

function isSessionRunning(state: CoreState, sessionId: string): boolean {
  const session = selectAnySession(state, sessionId);
  if (!session || session.status === "stopped") return false;
  return session.status === "running" || isLatestTurnRunning(state, sessionId);
}

function canAutoDrainIdle(state: CoreState, sessionId: string, requireIdleStatus: boolean): boolean {
  const queue = state.queuedPrompts[sessionId];
  if (!queue || queue.length === 0) return false;
  if (state.pausedQueueSessions[sessionId]) return false;
  if (state.pendingSends[sessionId]) return false;
  const session = selectAnySession(state, sessionId);
  if (!session || session.status === "stopped") return false;
  if (isLatestTurnRunning(state, sessionId)) return false;
  if (requireIdleStatus && session.status !== "idle") return false;
  return true;
}

function canAutoDrainSteer(state: CoreState, sessionId: string): boolean {
  const queue = state.queuedPrompts[sessionId];
  if (!queue || queue.length === 0) return false;
  if (state.pausedQueueSessions[sessionId]) return false;
  if (state.pendingSends[sessionId]) return false;
  return isSessionRunning(state, sessionId) && sessionSupportsMidTurnSteer(state, sessionId);
}

/**
 * アプリ全体で待機プロンプトキューの自動送出を一元管理する常駐ランナーを `CoreStore` へ接続する。
 * パネルのマウント状態に依存せず、別セッション・Inbox・Canvas 表示中もターン完了に合わせて先頭から送出する。
 */
export function attachPromptQueueRunner(
  store: CoreStore,
  initialReadySessions?: Iterable<string> | null,
): PromptQueueRunner {
  const drainingSessions = new Set<string>();
  const retryTimers = new Map<string, RetryTimerEntry>();
  let disposed = false;

  const clearRetryTimer = (sessionId: string) => {
    const entry = retryTimers.get(sessionId);
    if (!entry) return;
    clearTimeout(entry.timer);
    retryTimers.delete(sessionId);
  };

  const drainSession = async (sessionId: string, options: DrainOptions = {}): Promise<boolean> => {
    if (disposed || drainingSessions.has(sessionId)) return false;
    const requireIdleStatus = options.requireIdleStatus ?? true;
    const state = store.getState();
    const head = state.queuedPrompts[sessionId]?.[0];
    if (!head) return false;
    if (options.expectedHeadId !== undefined && head.id !== options.expectedHeadId) return false;

    if (canAutoDrainSteer(state, sessionId)) {
      clearRetryTimer(sessionId);
      drainingSessions.add(sessionId);
      let drainedAny = false;
      try {
        while (!disposed) {
          const current = store.getState();
          if (!canAutoDrainSteer(current, sessionId)) break;
          const nextHead = current.queuedPrompts[sessionId]?.[0];
          if (!nextHead) break;
          if (current.queueErrors[sessionId] !== undefined) {
            store.setQueuePaused(sessionId, false, null);
          }
          try {
            setActiveQueueItemId(store, sessionId, nextHead.id);
            await store.steerTurn(sessionId, nextHead.prompt, buildSendOptions(nextHead));
            store.removeQueuedPrompt(sessionId, nextHead.id);
            drainedAny = true;
          } catch (err) {
            if (isConflictError(err)) {
              // conflict は未受理・未永続化が保証されているため、一時停止にせず先頭へ保持し次の境界で再試行する。
              break;
            }
            store.setQueuePaused(sessionId, true, formatUserErrorMessage(err));
            break;
          } finally {
            setActiveQueueItemId(store, sessionId, null);
          }
        }
        return drainedAny;
      } finally {
        setActiveQueueItemId(store, sessionId, null);
        drainingSessions.delete(sessionId);
      }
    }

    if (options.steerOnly || !canAutoDrainIdle(state, sessionId, requireIdleStatus)) return false;

    clearRetryTimer(sessionId);
    drainingSessions.add(sessionId);
    // 送信開始前に古いキューエラーだけ解除する（送信応答後の後発 pausedQueueSessions を上書きしない）。
    if (state.queueErrors[sessionId] !== undefined) {
      store.setQueuePaused(sessionId, false, null);
    }
    setActiveQueueItemId(store, sessionId, head.id);
    try {
      await store.sendTurn(sessionId, head.prompt, buildSendOptions(head));
      store.removeQueuedPrompt(sessionId, head.id);
      return true;
    } catch (err) {
      if (isConflictError(err)) {
        const nextAttempt = (options.retryAttempt ?? 0) + 1;
        if (!disposed && nextAttempt <= QUEUE_RETRY_DELAYS_MS.length) {
          const delayMs = QUEUE_RETRY_DELAYS_MS[nextAttempt - 1];
          const timer = setTimeout(() => {
            if (retryTimers.get(sessionId)?.timer === timer) {
              retryTimers.delete(sessionId);
            }
            const current = store.getState();
            const currentHead = current.queuedPrompts[sessionId]?.[0];
            if (
              disposed ||
              !currentHead ||
              currentHead.id !== head.id ||
              current.pausedQueueSessions[sessionId] ||
              selectAnySession(current, sessionId)?.status !== "idle"
            ) {
              return;
            }
            void drainSession(sessionId, {
              requireIdleStatus: true,
              retryAttempt: nextAttempt,
              expectedHeadId: head.id,
            });
          }, delayMs);
          retryTimers.set(sessionId, { timer, itemId: head.id, attempt: nextAttempt });
        }
        return false;
      }
      store.setQueuePaused(sessionId, true, formatUserErrorMessage(err));
      return false;
    } finally {
      setActiveQueueItemId(store, sessionId, null);
      drainingSessions.delete(sessionId);
    }
  };

  const resumeSession = async (sessionId: string): Promise<boolean> => {
    clearRetryTimer(sessionId);
    store.setQueuePaused(sessionId, false);
    return drainSession(sessionId, { requireIdleStatus: true });
  };

  const sendItemExclusive = async (
    sessionId: string,
    itemId: string,
    prepare?: () => Promise<boolean>,
  ): Promise<boolean> => {
    if (disposed || drainingSessions.has(sessionId)) return false;
    clearRetryTimer(sessionId);
    drainingSessions.add(sessionId);
    setActiveQueueItemId(store, sessionId, itemId);
    const wasPausedBeforeInterrupt = Boolean(store.getState().pausedQueueSessions[sessionId]);
    try {
      if (prepare && !(await prepare())) return false;
      const item = store.getState().queuedPrompts[sessionId]?.find((entry) => entry.id === itemId);
      if (!item) return false;
      // 自身の prepare（cancelTurn）で立った一時停止は sendTurn 開始前に解除し、sendTurn 応答後の後発キャンセルを上書きしない。
      store.setQueuePaused(sessionId, false);
      try {
        await store.sendTurn(sessionId, item.prompt, buildSendOptions(item));
      } catch (err) {
        if (wasPausedBeforeInterrupt) store.setQueuePaused(sessionId, true);
        if (isConflictError(err)) return false;
        throw err;
      }
      store.removeQueuedPrompt(sessionId, item.id);
      return true;
    } finally {
      setActiveQueueItemId(store, sessionId, null);
      drainingSessions.delete(sessionId);
    }
  };

  const unsubscribeLive = store.subscribeLiveEvents((event) => {
    if (disposed) return;
    if (event.type === "agent_event" || event.type === "peer_agent_event") {
      const sid = event.session_id;
      if (event.event.kind === "turn_finished") {
        if (event.event.stop_reason === "completed") {
          void drainSession(sid, { requireIdleStatus: false });
        } else {
          clearRetryTimer(sid);
        }
        return;
      }
      if (event.event.kind === "turn_started" || event.event.kind === "tool_call_completed") {
        if (!store.getState().pausedQueueSessions[sid]) {
          void drainSession(sid, { steerOnly: true });
        }
      }
      return;
    }
    if (event.type === "session_updated" || event.type === "peer_session_updated") {
      const sid = event.session.session_id;
      if (event.session.status === "idle") {
        if (store.getState().pausedQueueSessions[sid]) {
          clearRetryTimer(sid);
          return;
        }
        void drainSession(sid, { requireIdleStatus: true });
      } else if (event.session.status === "running") {
        if (store.getState().pausedQueueSessions[sid]) {
          clearRetryTimer(sid);
          return;
        }
        void drainSession(sid, { steerOnly: true });
      }
    }
  });

  const unsubscribeState = store.subscribe(() => {
    const state = store.getState();
    for (const [sid, entry] of retryTimers) {
      const head = state.queuedPrompts[sid]?.[0];
      if (!head || head.id !== entry.itemId || state.pausedQueueSessions[sid] || !selectAnySession(state, sid)) {
        clearRetryTimer(sid);
      }
    }
  });

  // 動的 import 完了直後に、ロード中に届いた completed / idle イベントを取りこぼさないよう全対象セッションを評価する。
  for (const sid of initialReadySessions ?? []) {
    const state = store.getState();
    if (state.pausedQueueSessions[sid]) continue;
    const session = selectAnySession(state, sid);
    if (session && session.status !== "stopped") {
      void drainSession(sid, { requireIdleStatus: false });
    }
  }

  return {
    drainSession,
    resumeSession,
    sendItemExclusive,
    dispose() {
      disposed = true;
      unsubscribeLive();
      unsubscribeState();
      for (const sid of [...retryTimers.keys()]) clearRetryTimer(sid);
      const activeBySession = activeQueueItemByStore.get(store);
      if (activeBySession && activeBySession.size > 0) {
        activeBySession.clear();
        notifyActiveQueueItem();
      }
    },
  };
}
