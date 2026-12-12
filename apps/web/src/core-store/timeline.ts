import type { AttentionKind, NormalizedAgentEvent, TurnStopReason } from "@nexum/rpc-types";

export type ToolCallStatus = "running" | "ok" | "error";

export interface ToolCallView {
  callId: string;
  toolName: string;
  argumentsJson: string;
  output: string;
  status: ToolCallStatus;
  summary?: string;
}

/** ターン内の表示順を保つ断片。連続する同種の差分は 1 断片へ連結する。 */
export type TurnPart = { kind: "text"; text: string } | { kind: "thought"; text: string } | { kind: "tool"; callId: string };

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
}

export function emptyTimeline(): SessionTimeline {
  return { loaded: false, lastSeqId: 0, items: [], turns: {} };
}

function newTurn(turnId: string): TurnView {
  return { turnId, parts: [], toolCalls: {}, attention: [], leases: [], running: false };
}

function appendPart(parts: TurnPart[], kind: "text" | "thought", delta: string): TurnPart[] {
  const last = parts[parts.length - 1];
  if (last?.kind === kind) return [...parts.slice(0, -1), { kind, text: last.text + delta }];
  return [...parts, { kind, text: delta }];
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

/** 正規化エージェントイベントをセッションタイムラインへ投影する（`seq_id` の重複判定は呼び出し側で行う）。 */
export function applyAgentEvent(timeline: SessionTimeline, seqId: number, event: NormalizedAgentEvent): SessionTimeline {
  const next = projectEvent(timeline, seqId, event);
  return { ...next, lastSeqId: Math.max(next.lastSeqId, seqId) };
}

function projectEvent(timeline: SessionTimeline, seqId: number, event: NormalizedAgentEvent): SessionTimeline {
  switch (event.kind) {
    case "external_session_bound":
      return { ...timeline, externalSessionId: event.external_session_id };
    case "user_message":
      return updateTurn(timeline, event.turn_id, (turn) => ({ ...turn, userMessage: event.content }));
    case "turn_started":
      return updateTurn(timeline, event.turn_id, (turn) => ({ ...turn, running: true }));
    case "text_delta":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        parts: appendPart(turn.parts, "text", event.delta),
      }));
    case "thought_delta":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        parts: appendPart(turn.parts, "thought", event.delta),
      }));
    case "tool_call_requested":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        parts: turn.toolCalls[event.call_id] ? turn.parts : [...turn.parts, { kind: "tool", callId: event.call_id }],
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
        updateToolCall(turn, event.call_id, (call) => ({ ...call, output: call.output + event.delta })),
      );
    case "tool_call_completed":
      return updateTurn(timeline, event.turn_id, (turn) =>
        updateToolCall(turn, event.call_id, (call) => ({
          ...call,
          status: event.is_error ? "error" : "ok",
          summary: event.summary,
        })),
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
      const usage = { inputTokens: event.input_tokens, outputTokens: event.output_tokens };
      if (event.turn_id === undefined) return { ...timeline, sessionUsage: usage };
      return updateTurn(timeline, event.turn_id, (turn) => ({ ...turn, usage }));
    }
    case "turn_finished":
      return updateTurn(timeline, event.turn_id, (turn) => ({
        ...turn,
        running: false,
        stopReason: event.stop_reason,
      }));
    case "session_error":
      return addNotice(timeline, seqId, { kind: "session_error", code: event.code, message: event.message });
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
