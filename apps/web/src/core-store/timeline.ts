import type { AttentionKind, NormalizedAgentEvent, TurnStopReason } from "@nexum/rpc-types";
import { formatUserErrorMessage } from "../errors/formatUserError";

export type ToolCallStatus = "running" | "ok" | "error";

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

/** ターン内の表示順を保つ断片。連続する同種の差分は 1 断片へ連結する。 */
export type TurnPart =
  | ({ kind: "text"; text: string } & PartTiming)
  | ({ kind: "thought"; text: string } & PartTiming)
  | ({ kind: "tool"; callId: string } & PartTiming);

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

function appendPart(parts: TurnPart[], kind: "text" | "thought", delta: string, at: number | undefined): TurnPart[] {
  const last = parts[parts.length - 1];
  if (last?.kind === kind) {
    return [...parts.slice(0, -1), { ...last, text: last.text + delta, ...(at === undefined ? {} : { updatedAtMs: at }) }];
  }
  return [...parts, { kind, text: delta, ...timing(at) }];
}

/** ツール断片の最終更新時刻を進める。 */
function touchToolPart(turn: TurnView, callId: string, at: number | undefined): TurnView {
  if (at === undefined) return turn;
  return {
    ...turn,
    parts: turn.parts.map((part) => (part.kind === "tool" && part.callId === callId ? { ...part, updatedAtMs: at } : part)),
  };
}

function updateTurn(
  timeline: SessionTimeline,
  turnId: string,
  update: (turn: TurnView) => TurnView,
): SessionTimeline {
  const existing = timeline.turns[turnId];
  const items: TimelineItem[] = existing ? timeline.items : [...timeline.items, { type: "turn", turnId }];
  return { ...timeline, items, turns: { ...timeline.turns, [turnId]: update(existing ?? newTurn(turnId)) } };
}

function updateToolCall(turn: TurnView, callId: string, update: (call: ToolCallView) => ToolCallView): TurnView {
  const call = turn.toolCalls[callId];
  if (!call) return turn;
  return { ...turn, toolCalls: { ...turn.toolCalls, [callId]: update(call) } };
}

function addNotice(timeline: SessionTimeline, seqId: number, notice: SessionNotice): SessionTimeline {
  return { ...timeline, items: [...timeline.items, { type: "notice", seqId, notice }] };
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
  const next = projectEvent(timeline, seqId, event, timestampMs);
  return { ...next, lastSeqId: Math.max(next.lastSeqId, seqId) };
}

function projectEvent(timeline: SessionTimeline, seqId: number, event: NormalizedAgentEvent, at: number | undefined): SessionTimeline {
  switch (event.kind) {
    case "external_session_bound":
      return { ...timeline, externalSessionId: event.external_session_id };
    case "user_message":
      return updateTurn(timeline, event.turn_id, (turn) => ({ ...turn, userMessage: event.content }));
    case "turn_started":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        running: true,
        ...(at === undefined ? {} : { startedAtMs: at }),
      }));
    case "text_delta":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        parts: appendPart(turn.parts, "text", event.delta, at),
      }));
    case "thought_delta":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        parts: appendPart(turn.parts, "thought", event.delta, at),
      }));
    case "tool_call_requested":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        parts: turn.toolCalls[event.call_id] ? turn.parts : [...turn.parts, { kind: "tool", callId: event.call_id, ...timing(at) }],
        toolCalls: {
          ...turn.toolCalls,
          [event.call_id]: {
            callId: event.call_id,
            toolName: event.tool_name,
            argumentsJson: event.arguments_json,
            output: "",
            status: "running",
          },
        },
      }));
    case "tool_call_output_delta":
      return updateTurn(timeline, event.turn_id, (turn) =>
        touchToolPart(
          updateToolCall(turn, event.call_id, (call) => ({ ...call, output: call.output + event.delta })),
          event.call_id,
          at,
        ),
      );
    case "tool_call_completed":
      return updateTurn(timeline, event.turn_id, (turn) =>
        touchToolPart(
          updateToolCall(turn, event.call_id, (call) => ({
            ...call,
            status: event.is_error ? "error" : "ok",
            summary: event.summary,
          })),
          event.call_id,
          at,
        ),
      );
    case "attention_required":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        attention: [
          ...turn.attention,
          {
            attentionId: event.attention_id,
            reason: event.reason,
            kind: event.attention_kind,
            title: event.title,
            description: event.description,
          },
        ],
      }));
    case "lease_required":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        leases: [...turn.leases, { targetId: event.target_id, osUser: event.os_user, scope: event.scope }],
      }));
    case "context_compacted":
      return addNotice(timeline, seqId, { kind: "context_compacted", summary: event.summary });
    case "subagent_linked":
      return addNotice(timeline, seqId, {
        kind: "subagent_linked",
        childSessionId: event.child_session_id,
        role: event.role,
      });
    case "usage_reported": {
      const usage: UsageView = {
        inputTokens: event.input_tokens,
        outputTokens: event.output_tokens,
        ...(event.cached_input_tokens === undefined ? {} : { cachedInputTokens: event.cached_input_tokens }),
        ...(event.cache_creation_input_tokens === undefined
          ? {}
          : { cacheCreationInputTokens: event.cache_creation_input_tokens }),
      };
      if (event.turn_id === undefined) return { ...timeline, sessionUsage: usage, latestUsage: usage };
      return { ...updateTurn(timeline, event.turn_id, (turn) => ({ ...turn, usage })), latestUsage: usage };
    }
    case "turn_finished":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        running: false,
        stopReason: event.stop_reason,
        ...(at === undefined ? {} : { finishedAtMs: at }),
      }));
    case "session_error":
      return addNotice(timeline, seqId, {
        kind: "session_error",
        code: event.code,
        message: formatUserErrorMessage(Object.assign(new Error(event.message), { code: event.code })),
      });
  }
}

/** ターン使用量とセッション単位の使用量を合算する。 */
export function totalUsage(timeline: SessionTimeline): UsageView {
  const total = { inputTokens: 0, outputTokens: 0 };
  for (const usage of [...Object.values(timeline.turns).map((turn) => turn.usage), timeline.sessionUsage]) {
    if (!usage) continue;
    total.inputTokens += usage.inputTokens;
    total.outputTokens += usage.outputTokens;
  }
  return total;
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
