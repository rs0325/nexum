import type { NormalizedAgentEvent } from "@nexum/rpc-types";
import { describe, expect, it } from "vitest";
import { applyAgentEvent, applyAgentEventsBatch, emptyTimeline, type BatchAgentEvent } from "./timeline";

describe("applyAgentEventsBatch", () => {
  it("全イベント種別で applyAgentEvent の逐次適用と完全に一致し、元のスナップショットを変更しない", () => {
    const initialEvents: BatchAgentEvent[] = [
      { seqId: 1, timestampMs: 100, event: { kind: "external_session_bound", external_session_id: "ext-1" } },
      { seqId: 2, timestampMs: 110, event: { kind: "user_message", turn_id: "t1", content: "最初の質問" } },
      { seqId: 3, timestampMs: 120, event: { kind: "turn_started", turn_id: "t1" } },
      { seqId: 4, timestampMs: 130, event: { kind: "thought_delta", turn_id: "t1", delta: "思考A" } },
      { seqId: 5, timestampMs: 140, event: { kind: "text_delta", turn_id: "t1", delta: "回答前半" } },
      {
        seqId: 6,
        timestampMs: 150,
        event: {
          kind: "tool_call_requested",
          turn_id: "t1",
          call_id: "c1",
          tool_name: "Bash",
          arguments_json: '{"cmd":"echo hi"}',
        },
      },
    ];

    const base = applyAgentEventsBatch(emptyTimeline(), initialEvents);
    const baseSnapshot = structuredClone(base);

    const followupEvents: BatchAgentEvent[] = [
      { seqId: 7, timestampMs: 160, event: { kind: "tool_call_output_delta", turn_id: "t1", call_id: "c1", delta: "hi\n" } },
      { seqId: 8, timestampMs: 170, event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false, summary: "ok" } },
      { seqId: 9, timestampMs: 180, event: { kind: "text_delta", turn_id: "t1", delta: "回答後半" } },
      { seqId: 10, timestampMs: 190, event: { kind: "text_delta", turn_id: "t1", delta: "・追記" } },
      {
        seqId: 11,
        timestampMs: 200,
        event: {
          kind: "attention_required",
          turn_id: "t1",
          attention_id: "att-1",
          reason: "承認が必要",
          attention_kind: "tool_approval",
          title: "実行確認",
          description: "コマンドを実行しますか",
        },
      },
      {
        seqId: 12,
        timestampMs: 210,
        event: { kind: "lease_required", turn_id: "t1", target_id: "srv-1", os_user: "deploy", scope: "exec" },
      },
      {
        seqId: 13,
        timestampMs: 220,
        event: {
          kind: "usage_reported",
          turn_id: "t1",
          input_tokens: 120,
          output_tokens: 45,
          cached_input_tokens: 30,
          cache_creation_input_tokens: 10,
        },
      },
      { seqId: 14, timestampMs: 230, event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } },
      { seqId: 15, timestampMs: 240, event: { kind: "context_compacted", summary: "要約済み" } },
      { seqId: 16, timestampMs: 250, event: { kind: "subagent_linked", child_session_id: "s-child", role: "researcher" } },
      { seqId: 17, timestampMs: 260, event: { kind: "usage_reported", input_tokens: 200, output_tokens: 60 } },
      { seqId: 18, timestampMs: 270, event: { kind: "session_error", code: "internal_error", message: "boom" } },
    ];

    let folded = base;
    for (const item of followupEvents) {
      folded = applyAgentEvent(folded, item.seqId, item.event, item.timestampMs);
    }

    const batched = applyAgentEventsBatch(base, followupEvents);
    expect(batched).toEqual(folded);
    // 元の base スナップショットが一切書き換わっていないこと。
    expect(base).toEqual(baseSnapshot);
    // 空バッチは同一参照を返す。
    expect(applyAgentEventsBatch(batched, [])).toBe(batched);
  });

  it("数千件の連続イベントを高速に一括投影できる", () => {
    const events: BatchAgentEvent[] = [];
    let seqId = 1;
    for (let t = 0; t < 40; t += 1) {
      const turnId = `t-${t}`;
      events.push({ seqId: seqId++, timestampMs: seqId * 10, event: { kind: "user_message", turn_id: turnId, content: `Q${t}` } });
      events.push({ seqId: seqId++, timestampMs: seqId * 10, event: { kind: "turn_started", turn_id: turnId } });
      for (let d = 0; d < 97; d += 1) {
        const deltaEvent: NormalizedAgentEvent = { kind: "text_delta", turn_id: turnId, delta: "a" };
        events.push({ seqId: seqId++, timestampMs: seqId * 10, event: deltaEvent });
      }
      events.push({ seqId: seqId++, timestampMs: seqId * 10, event: { kind: "turn_finished", turn_id: turnId, stop_reason: "completed" } });
    }
    expect(events).toHaveLength(4000);

    const start = performance.now();
    const timeline = applyAgentEventsBatch(emptyTimeline(), events);
    const elapsedMs = performance.now() - start;

    expect(timeline.items).toHaveLength(40);
    expect(timeline.lastSeqId).toBe(4000);
    expect(timeline.turns["t-39"].parts).toEqual([
      expect.objectContaining({ kind: "text", text: "a".repeat(97) }),
    ]);
    expect(elapsedMs).toBeLessThan(200);
  });
});
