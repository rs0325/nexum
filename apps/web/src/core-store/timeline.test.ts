import type { NormalizedAgentEvent } from "@nexum/rpc-types";
import { describe, expect, it } from "vitest";
import { applyAgentEvent, applyAgentEventsBatch, emptyTimeline, prependTimeline, totalUsage, type BatchAgentEvent } from "./timeline";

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

  const STARTED_TOOLS: BatchAgentEvent[] = [
    { seqId: 1, timestampMs: 100, event: { kind: "turn_started", turn_id: "t1" } },
    { seqId: 2, timestampMs: 110, event: { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "Bash", arguments_json: "{}" } },
    { seqId: 3, timestampMs: 120, event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: true } },
    { seqId: 4, timestampMs: 130, event: { kind: "tool_call_requested", turn_id: "t1", call_id: "c2", tool_name: "Read", arguments_json: "{}" } },
  ];

  it.each([
    ["completed", "incomplete"],
    ["cancelled", "cancelled"],
    ["error", "error"],
  ] as const)("turn_finished(%s) で未完了ツールだけを %s で終了させ、入力を変更しない", (stopReason, status) => {
    const base = applyAgentEventsBatch(emptyTimeline(), STARTED_TOOLS);
    const snapshot = structuredClone(base);
    const { t1 } = applyAgentEvent(base, 5, { kind: "turn_finished", turn_id: "t1", stop_reason: stopReason }, 500).turns;
    expect(t1).toMatchObject({ running: false, stopReason, finishedAtMs: 500 });
    expect(t1.toolCalls.c1.status).toBe("error");
    expect(t1.toolCalls.c2.status).toBe(status);
    expect(t1.parts[1]).toMatchObject({ callId: "c2", startedAtMs: 130, updatedAtMs: 500 });
    expect(base).toEqual(snapshot);
  });

  it.each([
    ["user_message", { kind: "user_message", turn_id: "t2", content: "次" }],
    ["turn_started", { kind: "turn_started", turn_id: "t2" }],
  ] satisfies [string, NormalizedAgentEvent][])("後続ターンの %s では先行ターンを閉じない", (_kind, event) => {
    const base = applyAgentEventsBatch(emptyTimeline(), STARTED_TOOLS);
    const next = applyAgentEvent(base, 5, event, 900);
    expect(next.turns.t1).toBe(base.turns.t1);
    expect(next.turns.t1.running).toBe(true);
    expect(next.turns.t1.toolCalls.c2.status).toBe("running");
    expect(applyAgentEventsBatch(emptyTimeline(), [...STARTED_TOOLS, { seqId: 5, timestampMs: 900, event }])).toEqual(next);

    const late = applyAgentEvent(next, 6, { kind: "turn_finished", turn_id: "t1", stop_reason: "error" }, 1_000);
    expect(late.turns.t1).toMatchObject({ running: false, stopReason: "error", finishedAtMs: 1_000 });
    expect(late.turns.t1.toolCalls.c2.status).toBe("error");
  });

  it("同一ターンの追加ユーザー発話を parts の時系列位置へ残し、逐次適用と全件再生が一致する", () => {
    const events: BatchAgentEvent[] = [
      { seqId: 1, timestampMs: 100, event: { kind: "user_message", turn_id: "t1", content: "初回" } },
      { seqId: 2, timestampMs: 110, event: { kind: "turn_started", turn_id: "t1" } },
      { seqId: 3, timestampMs: 120, event: { kind: "text_delta", turn_id: "t1", delta: "途中" } },
      { seqId: 4, timestampMs: 130, event: { kind: "user_message", turn_id: "t1", content: "追加1" } },
      { seqId: 5, timestampMs: 140, event: { kind: "user_message", turn_id: "t1", content: "追加2" } },
      { seqId: 6, timestampMs: 150, event: { kind: "text_delta", turn_id: "t1", delta: "続き" } },
    ];
    const replayed = applyAgentEventsBatch(emptyTimeline(), events);
    expect(replayed.turns.t1).toMatchObject({ userMessage: "初回", running: true });
    expect(replayed.turns.t1.parts).toEqual([
      { kind: "text", text: "途中", startedAtMs: 120, updatedAtMs: 120 },
      { kind: "user", text: "追加1", startedAtMs: 130, updatedAtMs: 130 },
      { kind: "user", text: "追加2", startedAtMs: 140, updatedAtMs: 140 },
      { kind: "text", text: "続き", startedAtMs: 150, updatedAtMs: 150 },
    ]);

    const base = applyAgentEventsBatch(emptyTimeline(), events.slice(0, 3));
    const snapshot = structuredClone(base);
    const folded = events.slice(3).reduce((acc, e) => applyAgentEvent(acc, e.seqId, e.event, e.timestampMs), base);
    expect(folded).toEqual(replayed);
    expect(base).toEqual(snapshot);
  });

  it("出力直前の追加発話も初回発話を上書きせず、出力後に届いた最初の発話は parts へ入れる", () => {
    const early = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, event: { kind: "user_message", turn_id: "t1", content: "初回" } },
      { seqId: 2, event: { kind: "user_message", turn_id: "t1", content: "追加" } },
    ]);
    expect(early.turns.t1).toMatchObject({ userMessage: "初回", parts: [{ kind: "user", text: "追加" }] });

    const late = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, event: { kind: "text_delta", turn_id: "t1", delta: "出力" } },
      { seqId: 2, event: { kind: "user_message", turn_id: "t1", content: "追加" } },
    ]);
    expect(late.turns.t1.userMessage).toBeUndefined();
    expect(late.turns.t1.parts.map((part) => part.kind)).toEqual(["text", "user"]);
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

  it("ライブイベント適用後も oldestSeqId と olderItemCount を保持する", () => {
    const base = {
      ...applyAgentEventsBatch(emptyTimeline(), [
        { seqId: 50, event: { kind: "user_message", turn_id: "t5", content: "既存" } },
      ]),
      loaded: true,
      oldestSeqId: 50,
      olderItemCount: 4,
    };
    const next = applyAgentEvent(base, 51, { kind: "text_delta", turn_id: "t5", delta: "追記" });
    expect(next.oldestSeqId).toBe(50);
    expect(next.olderItemCount).toBe(4);
    expect(next.lastSeqId).toBe(51);
  });
});

describe("prependTimeline", () => {
  it("過去チャンクを先頭へ重複なく結合し、ライブ状態・lastSeqId・最新使用量を保持する", () => {
    const current = {
      ...applyAgentEventsBatch(emptyTimeline(), [
        { seqId: 100, event: { kind: "user_message", turn_id: "t2", content: "最新質問" } },
        { seqId: 101, event: { kind: "turn_started", turn_id: "t2" } },
        { seqId: 102, event: { kind: "text_delta", turn_id: "t2", delta: "進行中" } },
        { seqId: 103, event: { kind: "context_compacted", summary: "要約2" } },
        { seqId: 104, event: { kind: "usage_reported", turn_id: "t2", input_tokens: 300, output_tokens: 50 } },
      ]),
      loaded: true,
      oldestSeqId: 100,
      olderItemCount: 3,
    };
    const older = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, event: { kind: "external_session_bound", external_session_id: "ext-older" } },
      { seqId: 10, event: { kind: "user_message", turn_id: "t1", content: "過去質問" } },
      { seqId: 11, event: { kind: "text_delta", turn_id: "t1", delta: "過去回答" } },
      { seqId: 12, event: { kind: "usage_reported", turn_id: "t1", input_tokens: 100, output_tokens: 20 } },
      { seqId: 20, event: { kind: "context_compacted", summary: "要約1" } },
      // 万一の重複ターン・重複通知は current 側を優先して排除されること
      { seqId: 100, event: { kind: "user_message", turn_id: "t2", content: "古いコピー" } },
      { seqId: 103, event: { kind: "context_compacted", summary: "重複要約" } },
    ]);

    const merged = prependTimeline(current, older, { oldestSeqId: 10, olderItemCount: 1 });
    expect(merged.loaded).toBe(true);
    expect(merged.lastSeqId).toBe(104);
    expect(merged.oldestSeqId).toBe(10);
    expect(merged.olderItemCount).toBe(1);
    expect(merged.externalSessionId).toBe("ext-older");
    expect(merged.items).toEqual([
      { type: "turn", turnId: "t1" },
      { type: "notice", seqId: 20, notice: { kind: "context_compacted", summary: "要約1" } },
      { type: "turn", turnId: "t2" },
      { type: "notice", seqId: 103, notice: { kind: "context_compacted", summary: "要約2" } },
    ]);
    expect(merged.turns.t2.userMessage).toBe("最新質問");
    expect(merged.turns.t2.running).toBe(true);
    expect(merged.latestUsage).toEqual({ inputTokens: 300, outputTokens: 50 });
    expect(totalUsage(merged)).toEqual({ inputTokens: 400, outputTokens: 70 });
  });

  it("ピアセッションで current.lastSeqId が older.lastSeqId より小さくても上書きしない", () => {
    const current = {
      ...applyAgentEventsBatch(emptyTimeline(), [
        { seqId: 5, event: { kind: "text_delta", turn_id: "t2", delta: "peer-live" } },
      ]),
      loaded: true,
      lastSeqId: 5,
      oldestSeqId: 10000,
      olderItemCount: 1,
    };
    const older = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 9000, event: { kind: "text_delta", turn_id: "t1", delta: "peer-old" } },
    ]);
    const merged = prependTimeline(current, older, { oldestSeqId: 9000, olderItemCount: 0 });
    expect(merged.lastSeqId).toBe(5);
    expect(merged.olderItemCount).toBe(0);
    expect(merged.items.map((item) => (item.type === "turn" ? item.turnId : ""))).toEqual(["t1", "t2"]);
  });
});

describe("totalUsage", () => {
  it("ターン使用量とセッション使用量を合算する", () => {
    const timeline = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, event: { kind: "usage_reported", turn_id: "t1", input_tokens: 100, output_tokens: 30 } },
      { seqId: 2, event: { kind: "usage_reported", turn_id: "t2", input_tokens: 250, output_tokens: 70 } },
      { seqId: 3, event: { kind: "usage_reported", input_tokens: 50, output_tokens: 10 } },
    ]);
    expect(totalUsage(timeline)).toEqual({ inputTokens: 400, outputTokens: 110 });
  });

  it("使用量が変わらないイベントでは totalUsage の結果参照を再利用し、usage_reported で再集計する", () => {
    const base = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, timestampMs: 100, event: { kind: "turn_started", turn_id: "t1" } },
      { seqId: 2, timestampMs: 110, event: { kind: "usage_reported", turn_id: "t1", input_tokens: 100, output_tokens: 20 } },
    ]);
    const usageBefore = totalUsage(base);
    expect(usageBefore).toEqual({ inputTokens: 100, outputTokens: 20 });

    const afterDelta = applyAgentEvent(base, 3, { kind: "text_delta", turn_id: "t1", delta: "追記" }, 120);
    expect(totalUsage(afterDelta)).toBe(usageBefore);

    const afterUsage = applyAgentEvent(
      afterDelta,
      4,
      { kind: "usage_reported", turn_id: "t1", input_tokens: 150, output_tokens: 45 },
      130,
    );
    const usageAfter = totalUsage(afterUsage);
    expect(usageAfter).not.toBe(usageBefore);
    expect(usageAfter).toEqual({ inputTokens: 150, outputTokens: 45 });
  });

  it("tool_call_output_delta / tool_call_completed で対象ツール断片のみの updatedAtMs を更新する", () => {
    const base = applyAgentEventsBatch(emptyTimeline(), [
      { seqId: 1, timestampMs: 100, event: { kind: "turn_started", turn_id: "t1" } },
      { seqId: 2, timestampMs: 110, event: { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "Bash", arguments_json: "{}" } },
      { seqId: 3, timestampMs: 120, event: { kind: "tool_call_requested", turn_id: "t1", call_id: "c2", tool_name: "Read", arguments_json: "{}" } },
    ]);
    const next = applyAgentEvent(
      base,
      4,
      { kind: "tool_call_output_delta", turn_id: "t1", call_id: "c2", delta: "out" },
      200,
    );
    expect(next.turns.t1.parts[0]).toBe(base.turns.t1.parts[0]);
    expect(next.turns.t1.parts[0]).toMatchObject({ kind: "tool", callId: "c1", updatedAtMs: 110 });
    expect(next.turns.t1.parts[1]).toMatchObject({ kind: "tool", callId: "c2", updatedAtMs: 200 });
  });
});
