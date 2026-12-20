import type { AttentionKind, NormalizedAgentEvent, TurnStopReason } from "@nexum/rpc-types";
import { formatUserErrorMessage } from "../errors/formatUserError";

export type ToolCallStatus = "running" | "ok" | "error" | "cancelled";

export interface ToolCallView {
  callId: string;
  toolName: string;
  argumentsJson: string;
  output: string;
  status: ToolCallStatus;
  summary?: string;
}

/** 断片の開始・最終更新時刻。イベント時刻が渡された場合だけ記録する。 */
interface PartTiming {
  startedAtMs?: number;
  updatedAtMs?: number;
}

/** アシスタント出力の断片。連続する同種の差分は 1 断片へ連結する。 */
export type AssistantTurnPart =
  | ({ kind: "text"; text: string } & PartTiming)
  | ({ kind: "thought"; text: string } & PartTiming)
  | ({ kind: "tool"; callId: string } & PartTiming);

/** ターン内の表示順を保つ断片。`user` は実行中に途中送信されたユーザー発話。 */
export type TurnPart = AssistantTurnPart | ({ kind: "user"; text: string } & PartTiming);

/** ターン内の要対応通知。旧イベントには `kind` / `title` / `description` がない。 */
export interface AttentionNotice {
  attentionId: string;
  reason: string;
  kind?: AttentionKind;
  title?: string;
  description?: string;
}

export interface UsageView {
  inputTokens: number;
  outputTokens: number;
  cachedInputTokens?: number;
  cacheCreationInputTokens?: number;
}

/** 最新ターンのコンテキスト占有量。`usedTokens` は入力・キャッシュ読取・キャッシュ書込の合計。 */
export interface ContextUsage {
  usedTokens: number;
  inputTokens: number;
  cachedInputTokens: number;
  cacheCreationInputTokens: number;
  outputTokens: number;
}

export interface TurnView {
  turnId: string;
  userMessage?: string;
  parts: TurnPart[];
  toolCalls: Record<string, ToolCallView>;
  attention: AttentionNotice[];
  leases: { targetId: string; osUser: string; scope: string }[];
  usage?: UsageView;
  running: boolean;
  stopReason?: TurnStopReason;
  startedAtMs?: number;
  finishedAtMs?: number;
}

export type SessionNotice =
  | { kind: "context_compacted"; summary: string }
  | { kind: "subagent_linked"; childSessionId: string; role?: string }
  | { kind: "session_error"; code: string; message: string };

export type TimelineItem = { type: "turn"; turnId: string } | { type: "notice"; seqId: number; notice: SessionNotice };

export interface SessionTimeline {
  /** `session.events` の取得が完了したか。未完了の間に届いたイベントは保留する。 */
  loaded: boolean;
  /** このセッションに適用済みの最大 `seq_id`。 */
  lastSeqId: number;
  items: TimelineItem[];
  turns: Record<string, TurnView>;
  externalSessionId?: string;
  /** ターンに紐づかない使用量の最新値。 */
  sessionUsage?: UsageView;
  /** 最後に報告された使用量（ターン単位・セッション単位を問わない）。 */
  latestUsage?: UsageView;
  /** 現在の先頭境界 `seq_id`（次回の過去取得で `before_seq_id` に渡すカーソル）。 */
  oldestSeqId?: number;
  /** 現在の先頭より過去側に未取得のまま残っているアイテム数。 */
  olderItemCount?: number;
}

export function emptyTimeline(): SessionTimeline {
  return { loaded: false, lastSeqId: 0, items: [], turns: {} };
}

function newTurn(turnId: string): TurnView {
  return { turnId, parts: [], toolCalls: {}, attention: [], leases: [], running: false };
}

function timing(startedAtMs: number | undefined): PartTiming {
  return startedAtMs === undefined ? {} : { startedAtMs, updatedAtMs: startedAtMs };
}

export interface BatchAgentEvent {
  seqId: number;
  event: NormalizedAgentEvent;
  timestampMs?: number;
}

interface TurnCow {
  turn: TurnView;
  /** 入力スナップショット側の元ターン。新規作成ターンは `null` で、すべてのフィールドをそのまま更新できる。 */
  orig: TurnView | null;
}

function ensureParts(cow: TurnCow): TurnPart[] {
  if (cow.orig && cow.turn.parts === cow.orig.parts) cow.turn.parts = [...cow.turn.parts];
  return cow.turn.parts;
}

function ensureToolCalls(cow: TurnCow): Record<string, ToolCallView> {
  if (cow.orig && cow.turn.toolCalls === cow.orig.toolCalls) cow.turn.toolCalls = { ...cow.turn.toolCalls };
  return cow.turn.toolCalls;
}

function ensureToolCall(cow: TurnCow, callId: string): ToolCallView | undefined {
  if (!cow.turn.toolCalls[callId]) return undefined;
  const calls = ensureToolCalls(cow);
  if (cow.orig && calls[callId] === cow.orig.toolCalls[callId]) calls[callId] = { ...calls[callId] };
  return calls[callId];
}

function appendPart(cow: TurnCow, kind: "text" | "thought", delta: string, at: number | undefined): void {
  const parts = ensureParts(cow);
  const idx = parts.length - 1;
  const last = parts[idx];
  if (last?.kind === kind) {
    if (cow.orig && last === cow.orig.parts[idx]) parts[idx] = { ...last };
    const target = parts[idx] as Extract<TurnPart, { kind: "text" | "thought" }>;
    target.text += delta;
    if (at !== undefined) target.updatedAtMs = at;
    return;
  }
  parts.push({ kind, text: delta, ...timing(at) });
}

/** ツール断片の最終更新時刻を進める（対象が存在する場合だけ遅延コピーする）。 */
function touchToolPart(cow: TurnCow, callId: string, at: number | undefined): void {
  if (at === undefined) return;
  for (let i = cow.turn.parts.length - 1; i >= 0; i -= 1) {
    const part = cow.turn.parts[i];
    if (part.kind === "tool" && part.callId === callId) {
      const parts = ensureParts(cow);
      if (cow.orig && part === cow.orig.parts[i]) parts[i] = { ...part };
      parts[i].updatedAtMs = at;
    }
  }
}

const UNFINISHED_TOOL_STATUS: Record<TurnStopReason, ToolCallStatus> = {
  completed: "ok",
  cancelled: "cancelled",
  error: "error",
};

/** 完了通知のないまま残った `running` ツールを `status` で終了させる。 */
function finishRunningTools(cow: TurnCow, status: ToolCallStatus, at?: number): void {
  for (const callId of Object.keys(cow.turn.toolCalls)) {
    if (cow.turn.toolCalls[callId].status !== "running") continue;
    const call = ensureToolCall(cow, callId);
    if (call) call.status = status;
    touchToolPart(cow, callId, at);
  }
}

/**
 * 正規化エージェントイベントをセッションタイムラインへ投影する（`seq_id` の重複判定は呼び出し側で行う）。
 * `timestampMs` を渡すとターン・断片の開始/終了時刻を記録する。
 */
export function applyAgentEvent(
  timeline: SessionTimeline,
  seqId: number,
  event: NormalizedAgentEvent,
  timestampMs?: number,
): SessionTimeline {
  return applyAgentEventsBatch(timeline, [{ seqId, event, timestampMs }]);
}

/**
 * 複数の正規化エージェントイベントを遅延フィールド単位 Copy-on-Write で O(N) 一括投影する。
 * 単一イベント適用時は未変更フィールドを複製せず、複数イベント一括適用時も入力 `base` を変更しない。
 */
export function applyAgentEventsBatch(
  base: SessionTimeline,
  events: readonly BatchAgentEvent[],
): SessionTimeline {
  if (events.length === 0) return base;

  let items = base.items;
  let turns = base.turns;
  const owned = new Map<string, TurnCow>();
  let lastSeqId = base.lastSeqId;
  let externalSessionId = base.externalSessionId;
  let sessionUsage = base.sessionUsage;
  let latestUsage = base.latestUsage;

  const ensureItems = (): TimelineItem[] => (items === base.items ? (items = [...items]) : items);
  const ensureTurns = (): Record<string, TurnView> => (turns === base.turns ? (turns = { ...turns }) : turns);

  const ensureTurn = (turnId: string): TurnCow => {
    let cow = owned.get(turnId);
    if (cow) return cow;
    const existing = turns[turnId];
    if (!existing) {
      const turn = newTurn(turnId);
      ensureTurns()[turnId] = turn;
      ensureItems().push({ type: "turn", turnId });
      cow = { turn, orig: null };
    } else {
      const turn = { ...existing };
      ensureTurns()[turnId] = turn;
      cow = { turn, orig: existing };
    }
    owned.set(turnId, cow);
    return cow;
  };

  let runningTurnIds: Set<string> | undefined;
  /** `turn_finished` が欠落した先行ターンを、後続ターンの開始時点で閉じる。 */
  const closePrecedingTurns = (turnId: string, at: number | undefined): Set<string> => {
    runningTurnIds ??= new Set(
      Object.values(turns)
        .filter((turn) => turn.running)
        .map((turn) => turn.turnId),
    );
    for (const runningId of runningTurnIds) {
      if (runningId === turnId) continue;
      const cow = ensureTurn(runningId);
      cow.turn.running = false;
      if (at !== undefined) cow.turn.finishedAtMs ??= at;
      finishRunningTools(cow, "cancelled");
      runningTurnIds.delete(runningId);
    }
    return runningTurnIds;
  };

  for (const { seqId, event, timestampMs: at } of events) {
    switch (event.kind) {
      case "external_session_bound":
        externalSessionId = event.external_session_id;
        break;
      case "user_message": {
        closePrecedingTurns(event.turn_id, at);
        const cow = ensureTurn(event.turn_id);
        if (cow.turn.userMessage === undefined && cow.turn.parts.length === 0) cow.turn.userMessage = event.content;
        else ensureParts(cow).push({ kind: "user", text: event.content, ...timing(at) });
        break;
      }
      case "turn_started": {
        closePrecedingTurns(event.turn_id, at).add(event.turn_id);
        const { turn } = ensureTurn(event.turn_id);
        turn.running = true;
        if (at !== undefined) turn.startedAtMs = at;
        break;
      }
      case "text_delta":
        appendPart(ensureTurn(event.turn_id), "text", event.delta, at);
        break;
      case "thought_delta":
        appendPart(ensureTurn(event.turn_id), "thought", event.delta, at);
        break;
      case "tool_call_requested": {
        const cow = ensureTurn(event.turn_id);
        const calls = ensureToolCalls(cow);
        if (!calls[event.call_id]) {
          ensureParts(cow).push({ kind: "tool", callId: event.call_id, ...timing(at) });
        }
        calls[event.call_id] = {
          callId: event.call_id,
          toolName: event.tool_name,
          argumentsJson: event.arguments_json,
          output: "",
          status: "running",
        };
        break;
      }
      case "tool_call_output_delta": {
        const cow = ensureTurn(event.turn_id);
        const call = ensureToolCall(cow, event.call_id);
        if (call) call.output += event.delta;
        touchToolPart(cow, event.call_id, at);
        break;
      }
      case "tool_call_completed": {
        const cow = ensureTurn(event.turn_id);
        const call = ensureToolCall(cow, event.call_id);
        if (call) {
          call.status = event.is_error ? "error" : "ok";
          call.summary = event.summary;
        }
        touchToolPart(cow, event.call_id, at);
        break;
      }
      case "attention_required": {
        const cow = ensureTurn(event.turn_id);
        if (cow.orig && cow.turn.attention === cow.orig.attention) cow.turn.attention = [...cow.turn.attention];
        cow.turn.attention.push({
          attentionId: event.attention_id,
          reason: event.reason,
          kind: event.attention_kind,
          title: event.title,
          description: event.description,
        });
        break;
      }
      case "lease_required": {
        const cow = ensureTurn(event.turn_id);
        if (cow.orig && cow.turn.leases === cow.orig.leases) cow.turn.leases = [...cow.turn.leases];
        cow.turn.leases.push({
          targetId: event.target_id,
          osUser: event.os_user,
          scope: event.scope,
        });
        break;
      }
      case "context_compacted":
        ensureItems().push({ type: "notice", seqId, notice: { kind: "context_compacted", summary: event.summary } });
        break;
      case "subagent_linked":
        ensureItems().push({
          type: "notice",
          seqId,
          notice: {
            kind: "subagent_linked",
            childSessionId: event.child_session_id,
            role: event.role,
          },
        });
        break;
      case "usage_reported": {
        const usage: UsageView = {
          inputTokens: event.input_tokens,
          outputTokens: event.output_tokens,
          ...(event.cached_input_tokens === undefined ? {} : { cachedInputTokens: event.cached_input_tokens }),
          ...(event.cache_creation_input_tokens === undefined
            ? {}
            : { cacheCreationInputTokens: event.cache_creation_input_tokens }),
        };
        latestUsage = usage;
        if (event.turn_id === undefined) {
          sessionUsage = usage;
        } else {
          ensureTurn(event.turn_id).turn.usage = usage;
        }
        break;
      }
      case "turn_finished": {
        const cow = ensureTurn(event.turn_id);
        cow.turn.running = false;
        cow.turn.stopReason = event.stop_reason;
        if (at !== undefined) cow.turn.finishedAtMs ??= at;
        finishRunningTools(cow, UNFINISHED_TOOL_STATUS[event.stop_reason], at);
        runningTurnIds?.delete(event.turn_id);
        break;
      }
      case "session_error":
        ensureItems().push({
          type: "notice",
          seqId,
          notice: {
            kind: "session_error",
            code: event.code,
            message: formatUserErrorMessage(Object.assign(new Error(event.message), { code: event.code })),
          },
        });
        break;
    }
    if (seqId > lastSeqId) lastSeqId = seqId;
  }

  return {
    loaded: base.loaded,
    lastSeqId,
    items,
    turns,
    ...(externalSessionId === undefined ? {} : { externalSessionId }),
    ...(sessionUsage === undefined ? {} : { sessionUsage }),
    ...(latestUsage === undefined ? {} : { latestUsage }),
    ...(base.oldestSeqId === undefined ? {} : { oldestSeqId: base.oldestSeqId }),
    ...(base.olderItemCount === undefined ? {} : { olderItemCount: base.olderItemCount }),
  };
}

/** 過去チャンクのタイムラインを `current` の先頭へ重複なく結合し、ライブ状態と `lastSeqId` を保持する。 */
export function prependTimeline(
  current: SessionTimeline,
  older: SessionTimeline,
  meta?: { oldestSeqId?: number; olderItemCount?: number },
): SessionTimeline {
  const noticeSeqIds = new Set<number>();
  for (const item of current.items) {
    if (item.type === "notice") noticeSeqIds.add(item.seqId);
  }
  const olderItems = older.items.filter((item) =>
    item.type === "turn" ? !(item.turnId in current.turns) : !noticeSeqIds.has(item.seqId),
  );
  const externalSessionId = current.externalSessionId ?? older.externalSessionId;
  const sessionUsage = current.sessionUsage ?? older.sessionUsage;
  const latestUsage = current.latestUsage ?? older.latestUsage;
  const oldestSeqId = meta?.oldestSeqId ?? older.oldestSeqId;
  const olderItemCount = meta?.olderItemCount ?? older.olderItemCount;
  return {
    loaded: current.loaded,
    lastSeqId: current.lastSeqId,
    items: olderItems.length > 0 ? [...olderItems, ...current.items] : current.items,
    turns: olderItems.length > 0 ? { ...older.turns, ...current.turns } : current.turns,
    ...(externalSessionId === undefined ? {} : { externalSessionId }),
    ...(sessionUsage === undefined ? {} : { sessionUsage }),
    ...(latestUsage === undefined ? {} : { latestUsage }),
    ...(oldestSeqId === undefined ? {} : { oldestSeqId }),
    ...(olderItemCount === undefined ? {} : { olderItemCount }),
  };
}

/** ターン使用量とセッション単位の使用量を合算する。 */
export function totalUsage(timeline: SessionTimeline): UsageView {
  let inputTokens = 0;
  let outputTokens = 0;
  for (const key in timeline.turns) {
    const usage = timeline.turns[key].usage;
    if (!usage) continue;
    inputTokens += usage.inputTokens;
    outputTokens += usage.outputTokens;
  }
  if (timeline.sessionUsage) {
    inputTokens += timeline.sessionUsage.inputTokens;
    outputTokens += timeline.sessionUsage.outputTokens;
  }
  return { inputTokens, outputTokens };
}

/**
 * 最後に報告された使用量からコンテキスト占有量を返す（累計ではない）。
 * `turn_id` 付き・なしの報告が混在しても最新の報告を使い、未報告なら `null`。
 */
export function latestContextUsage(timeline: SessionTimeline): ContextUsage | null {
  const usage = timeline.latestUsage;
  if (!usage) return null;
  const cachedInputTokens = usage.cachedInputTokens ?? 0;
  const cacheCreationInputTokens = usage.cacheCreationInputTokens ?? 0;
  return {
    usedTokens: usage.inputTokens + cachedInputTokens + cacheCreationInputTokens,
    inputTokens: usage.inputTokens,
    cachedInputTokens,
    cacheCreationInputTokens,
    outputTokens: usage.outputTokens,
  };
}
