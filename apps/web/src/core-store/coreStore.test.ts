import type {
  AttentionItem,
  CanvasGetGraphResult,
  DaemonEvent,
  HarnessSummary,
  NormalizedAgentEvent,
  PeerGroupStatusResult,
  PeerMemberSummary,
  PersistedSessionEvent,
  ProjectRecord,
  ProviderConnectionView,
  ProviderKeyStatus,
  SessionEventsParams,
  SessionSummary,
  WorkflowRunDetail,
  WorkspaceRecord,
  WsServerEnvelope,
} from "@nexum/rpc-types";
import { describe, expect, it, vi } from "vitest";
import type { RpcCaller, RpcMethod } from "../daemon-client";
import { DaemonRpcError } from "../daemon-client/http";
import { auditLog, dbProfile, deferred, lease, target } from "../panels/remoteTestSupport";
import {
  CoreStore,
  formatPeerScopedId,
  isPeerScopedId,
  parsePeerScopedId,
  PEER_SCRATCH_WORKSPACE_SENTINEL,
  REMOTE_AUDIT_LIMIT,
  selectActiveWorkflowRunCount,
  selectAnySession,
  selectAnyWorkspace,
  selectPendingAttentionCount,
  selectSessionPeer,
  selectSortedAttentionItems,
} from "./coreStore";
import { totalUsage } from "./timeline";

const workspace: WorkspaceRecord = {
  workspace_id: "w1",
  name: "repo",
  root_path: "/work/repo",
  is_git_repo: true,
  sort_order: 0,
  is_collapsed: false,
  created_at_ms: 1,
  updated_at_ms: 1,
};

const session: SessionSummary = {
  session_id: "s1",
  workspace_id: "w1",
  driver_id: "mock",
  title: "Session 1",
  status: "idle",
  target: { kind: "local", working_dir: "/work/repo" },
  sort_order: 0,
  project_sort_order: 0,
  created_at_ms: 1,
  updated_at_ms: 1,
};

type Handlers = Partial<Record<RpcMethod, (params: unknown) => unknown>>;

function fakeRpc(overrides: Handlers = {}) {
  const handlers: Handlers = {
    "workspace.list": () => ({ workspaces: [workspace] }),
    "driver.list": () => ({ drivers: [] }),
    "session.list": () => ({ sessions: [session] }),
    "pty.list": () => ({ ptys: [] }),
    "attention.list": () => ({ items: [] }),
    "worktree.list": () => ({ worktrees: [] }),
    "session.events": () => ({ events: [], has_more: false }),
    ...overrides,
  };
  const calls: { method: string; params: unknown }[] = [];
  const rpc = (async (method: RpcMethod, params?: unknown) => {
    calls.push({ method, params });
    const handler = handlers[method];
    if (!handler) throw new Error(`unexpected rpc ${method}`);
    return handler(params);
  }) as RpcCaller;
  return { rpc, calls };
}

function envelope(seqId: number, event: DaemonEvent): WsServerEnvelope {
  return { seq_id: seqId, timestamp_ms: seqId, event };
}

function agent(seqId: number, event: NormalizedAgentEvent, sessionId = "s1"): WsServerEnvelope {
  return envelope(seqId, { type: "agent_event", session_id: sessionId, event });
}

function connected(currentSeqId: number): WsServerEnvelope {
  return envelope(currentSeqId, { type: "connected", server_version: "0.2", current_seq_id: currentSeqId });
}

function persisted(seqId: number, event: NormalizedAgentEvent): PersistedSessionEvent {
  return { seq_id: seqId, session_id: "s1", event, created_at_ms: seqId };
}

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

/** 初回接続でハイドレーションし、s1 の会話履歴を取得済みにしたストアを返す。 */
async function liveStore(currentSeqId = 0, overrides: Handlers = {}) {
  const fake = fakeRpc(overrides);
  const store = new CoreStore(fake.rpc);
  store.onEnvelope(connected(currentSeqId));
  await flush();
  await store.ensureSessionEvents("s1");
  return { store, ...fake };
}

function textOf(store: CoreStore, turnId = "t1"): string {
  const turn = store.getState().sessionTurns.s1.turns[turnId];
  return turn.parts.map((part) => (part.kind === "text" ? part.text : "")).join("");
}

describe("CoreStore", () => {
  it("初回接続でハイドレーションし、seq_id を current_seq_id で確定する", async () => {
    const { store, calls } = await liveStore(4);
    const state = store.getState();
    expect(calls.map((c) => c.method)).toEqual(
      expect.arrayContaining(["workspace.list", "driver.list", "session.list", "pty.list", "attention.list", "worktree.list"]),
    );
    expect(calls.find((c) => c.method === "session.list")?.params).toEqual({ include_completed: true });
    expect(state).toMatchObject({
      hydrated: true,
      connectionStatus: "live",
      activeWorkspaceId: "w1",
      lastConfirmedSeqId: 4,
      highestSeenSeqId: 4,
    });
    expect(state.sessions.s1.title).toBe("Session 1");
    expect(store.resumeSeqId()).toBe(4);
  });

  it("TextDelta / ThoughtDelta / ToolCall* / UsageReported / TurnFinished を順序どおりターンへ投影する", async () => {
    const { store } = await liveStore();
    const events: NormalizedAgentEvent[] = [
      { kind: "user_message", turn_id: "t1", content: "hello" },
      { kind: "turn_started", turn_id: "t1" },
      { kind: "thought_delta", turn_id: "t1", delta: "think " },
      { kind: "thought_delta", turn_id: "t1", delta: "more" },
      { kind: "text_delta", turn_id: "t1", delta: "Hi" },
      { kind: "text_delta", turn_id: "t1", delta: " there" },
      { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "read", arguments_json: '{"p":1}' },
      { kind: "tool_call_output_delta", turn_id: "t1", call_id: "c1", delta: "line1\n" },
      { kind: "tool_call_output_delta", turn_id: "t1", call_id: "c1", delta: "line2" },
      { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false, summary: "ok" },
      { kind: "text_delta", turn_id: "t1", delta: "Done." },
      { kind: "attention_required", turn_id: "t1", attention_id: "a1", reason: "approve" },
      { kind: "lease_required", turn_id: "t1", target_id: "host", os_user: "dev", scope: "write" },
      { kind: "usage_reported", turn_id: "t1", input_tokens: 10, output_tokens: 20 },
      { kind: "usage_reported", input_tokens: 1, output_tokens: 2 },
      { kind: "context_compacted", summary: "short" },
      { kind: "subagent_linked", child_session_id: "s2", role: "review" },
      { kind: "external_session_bound", external_session_id: "ext-1" },
      { kind: "session_error", code: "boom", message: "failed" },
      { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" },
    ];
    events.forEach((event, index) => store.onEnvelope(agent(index + 1, event)));

    const timeline = store.getState().sessionTurns.s1;
    const turn = timeline.turns.t1;
    expect(turn.userMessage).toBe("hello");
    // ライブイベントはエンベロープの `timestamp_ms`（このテストでは seq_id と同値）で断片の開始・更新時刻を記録する。
    expect(turn.parts).toEqual([
      { kind: "thought", text: "think more", startedAtMs: 3, updatedAtMs: 4 },
      { kind: "text", text: "Hi there", startedAtMs: 5, updatedAtMs: 6 },
      { kind: "tool", callId: "c1", startedAtMs: 7, updatedAtMs: 10 },
      { kind: "text", text: "Done.", startedAtMs: 11, updatedAtMs: 11 },
    ]);
    expect(turn.toolCalls.c1).toEqual({
      callId: "c1",
      toolName: "read",
      argumentsJson: '{"p":1}',
      output: "line1\nline2",
      status: "ok",
      summary: "ok",
    });
    expect(turn.attention).toEqual([{ attentionId: "a1", reason: "approve" }]);
    expect(turn.leases).toEqual([{ targetId: "host", osUser: "dev", scope: "write" }]);
    expect(turn).toMatchObject({ running: false, stopReason: "completed", usage: { inputTokens: 10, outputTokens: 20 } });
    expect(totalUsage(timeline)).toEqual({ inputTokens: 11, outputTokens: 22 });
    expect(timeline.externalSessionId).toBe("ext-1");
    expect(timeline.items.map((item) => (item.type === "turn" ? item.turnId : item.notice.kind))).toEqual([
      "t1",
      "context_compacted",
      "subagent_linked",
      "session_error",
    ]);
    expect(store.getState().lastConfirmedSeqId).toBe(events.length);
  });

  it("session_error の本文は RPC コードの翻訳か安全な文言だけを保持し、内部診断・パスを残さない", async () => {
    const { store } = await liveStore();
    store.onEnvelope(agent(1, { kind: "session_error", code: "driver_crashed", message: "failed" }));
    store.onEnvelope(
      agent(2, { kind: "session_error", code: "driver_crashed", message: "panicked at src/main.rs:10:5 in /home/dev/.nexum" }),
    );
    store.onEnvelope(agent(3, { kind: "session_error", code: "driver_unavailable", message: "spawn /usr/bin/claude: os error 2" }));
    const messages = store
      .getState()
      .sessionTurns.s1.items.map((item) => (item.type === "notice" && item.notice.kind === "session_error" ? item.notice.message : null));
    expect(messages).toEqual(["failed", "処理に失敗しました。しばらく待ってから再度お試しください。", "ドライバーを利用できません"]);
  });

  it("ツール呼び出しのエラー完了をエラー状態として投影する", async () => {
    const { store } = await liveStore();
    store.onEnvelope(agent(1, { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "x", arguments_json: "{}" }));
    store.onEnvelope(agent(2, { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: true }));
    expect(store.getState().sessionTurns.s1.turns.t1.toolCalls.c1.status).toBe("error");
  });

  it("重複 seq_id の封筒を冪等に無視する", async () => {
    const { store } = await liveStore();
    const delta = agent(1, { kind: "text_delta", turn_id: "t1", delta: "a" });
    store.onEnvelope(delta);
    store.onEnvelope(delta);
    store.onEnvelope(agent(1, { kind: "text_delta", turn_id: "t1", delta: "b" }));
    expect(textOf(store)).toBe("a");
    expect(store.getState().highestSeenSeqId).toBe(1);
  });

  it("再接続時は ReplayCompleted まで lastConfirmedSeqId を進めず、リプレイ途中の再切断でも取りこぼさない", async () => {
    const { store } = await liveStore();
    store.onEnvelope(agent(1, { kind: "text_delta", turn_id: "t1", delta: "A" }));
    store.onEnvelope(agent(2, { kind: "text_delta", turn_id: "t1", delta: "B" }));
    store.onDisconnected();
    expect(store.getState().connectionStatus).toBe("offline");
    expect(store.resumeSeqId()).toBe(2);

    // 1 回目の再接続: リプレイ途中で切断される
    store.onEnvelope(connected(5));
    expect(store.getState()).toMatchObject({ isReplaying: true, connectionStatus: "replaying" });
    store.onEnvelope(agent(3, { kind: "text_delta", turn_id: "t1", delta: "C" }));
    expect(store.getState()).toMatchObject({ lastConfirmedSeqId: 2, highestSeenSeqId: 3 });
    store.onDisconnected();
    expect(store.resumeSeqId()).toBe(2);

    // 2 回目の再接続: 同じ地点からリプレイされ、適用済みの 3 は無視される
    store.onEnvelope(connected(5));
    store.onEnvelope(agent(3, { kind: "text_delta", turn_id: "t1", delta: "C" }));
    store.onEnvelope(agent(4, { kind: "text_delta", turn_id: "t1", delta: "D" }));
    store.onEnvelope(agent(5, { kind: "text_delta", turn_id: "t1", delta: "E" }));
    expect(store.getState().lastConfirmedSeqId).toBe(2);
    store.onEnvelope(envelope(5, { type: "replay_completed", replayed_count: 3, up_to_seq_id: 5 }));

    expect(textOf(store)).toBe("ABCDE");
    expect(store.getState()).toMatchObject({
      isReplaying: false,
      connectionStatus: "live",
      lastConfirmedSeqId: 5,
    });

    // リプレイ完了後のライブ封筒は確定 seq_id を進める
    store.onEnvelope(agent(6, { kind: "text_delta", turn_id: "t1", delta: "F" }));
    expect(store.resumeSeqId()).toBe(6);
  });

  it("切断中に新規イベントがなければリプレイ待ちにならない", async () => {
    const { store } = await liveStore(7);
    store.onDisconnected();
    store.onEnvelope(connected(7));
    expect(store.getState()).toMatchObject({ isReplaying: false, connectionStatus: "live", lastConfirmedSeqId: 7 });
  });

  it("WebView 再生成後の初回接続で session.events のページングから会話を完全に再構築する", async () => {
    const pages: Record<number, { events: PersistedSessionEvent[]; has_more: boolean }> = {
      0: {
        events: [
          persisted(1, { kind: "user_message", turn_id: "t1", content: "q" }),
          persisted(2, { kind: "turn_started", turn_id: "t1" }),
          persisted(3, { kind: "text_delta", turn_id: "t1", delta: "an" }),
        ],
        has_more: true,
      },
      3: {
        events: [
          persisted(4, { kind: "text_delta", turn_id: "t1", delta: "swer" }),
          persisted(5, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
        ],
        has_more: false,
      },
    };
    const eventsHandler = vi.fn((params: unknown) => pages[(params as SessionEventsParams).after_seq_id ?? 0]);
    const fake = fakeRpc({ "session.events": eventsHandler });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(5));
    await flush();
    await store.ensureSessionEvents("s1");

    expect(eventsHandler).toHaveBeenCalledTimes(2);
    const turn = store.getState().sessionTurns.s1.turns.t1;
    expect(turn).toMatchObject({ userMessage: "q", running: false, stopReason: "completed" });
    expect(textOf(store)).toBe("answer");

    // 再構築済みの seq_id 以下は無視し、以降のライブイベントを追記する
    store.onEnvelope(agent(5, { kind: "text_delta", turn_id: "t1", delta: "!" }));
    store.onEnvelope(agent(6, { kind: "text_delta", turn_id: "t2", delta: "next" }));
    expect(textOf(store)).toBe("answer");
    expect(textOf(store, "t2")).toBe("next");
  });

  it("session.events 取得中に届いたイベントを取得完了後に重複なく適用する", async () => {
    let resolveEvents!: (value: unknown) => void;
    const fake = fakeRpc({ "session.events": () => new Promise((resolve) => (resolveEvents = resolve)) });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(0));
    await flush();
    const loading = store.ensureSessionEvents("s1");

    store.onEnvelope(agent(1, { kind: "text_delta", turn_id: "t1", delta: "x" }));
    store.onEnvelope(agent(2, { kind: "text_delta", turn_id: "t1", delta: "y" }));
    resolveEvents({ events: [persisted(1, { kind: "text_delta", turn_id: "t1", delta: "x" })], has_more: false });
    await loading;

    expect(textOf(store)).toBe("xy");
    expect(store.getState().sessionTurns.s1.loaded).toBe(true);
  });

  it("初回ロードは tail_items: 24 で末尾先行取得し、loadOlderSessionEvents で過去チャンクをライブ維持のまま先頭結合する", async () => {
    let resolveOlder!: (value: unknown) => void;
    const eventsHandler = vi.fn((params: unknown) => {
      const p = params as SessionEventsParams;
      if (p.before_seq_id !== undefined) {
        return new Promise((resolve) => {
          resolveOlder = resolve;
        });
      }
      if (!p.after_seq_id) {
        return {
          events: [
            persisted(50, { kind: "user_message", turn_id: "t5", content: "q5" }),
            persisted(51, { kind: "text_delta", turn_id: "t5", delta: "a5" }),
          ],
          has_more: true,
          oldest_seq_id: 50,
          older_item_count: 4,
        };
      }
      return {
        events: [persisted(52, { kind: "turn_finished", turn_id: "t5", stop_reason: "completed" })],
        has_more: false,
      };
    });
    const fake = fakeRpc({ "session.events": eventsHandler });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(52));
    await flush();
    await store.ensureSessionEvents("s1");

    expect(eventsHandler).toHaveBeenNthCalledWith(1, { session_id: "s1", tail_items: 24, limit: 2000 });
    expect(eventsHandler).toHaveBeenNthCalledWith(2, { session_id: "s1", after_seq_id: 51, limit: 2000 });
    expect(store.getState().sessionTurns.s1).toMatchObject({
      loaded: true,
      lastSeqId: 52,
      oldestSeqId: 50,
      olderItemCount: 4,
    });

    // 過去チャンク取得開始と同時に二重呼び出ししても RPC は 1 回だけ。
    const firstOlder = store.loadOlderSessionEvents("s1", 24);
    const dupOlder = store.loadOlderSessionEvents("s1", 24);
    expect(eventsHandler).toHaveBeenCalledTimes(3);
    expect(eventsHandler).toHaveBeenNthCalledWith(3, {
      session_id: "s1",
      before_seq_id: 50,
      tail_items: 24,
      limit: 2000,
    });

    // 取得中にライブイベントが末尾へ到着しても上書き・消失しないこと。
    store.onEnvelope(agent(53, { kind: "user_message", turn_id: "t6", content: "live-q" }));
    store.onEnvelope(agent(54, { kind: "text_delta", turn_id: "t6", delta: "live-a" }));

    resolveOlder({
      events: [
        persisted(10, { kind: "user_message", turn_id: "t1", content: "old-q" }),
        persisted(11, { kind: "text_delta", turn_id: "t1", delta: "old-a" }),
      ],
      has_more: false,
      oldest_seq_id: 10,
      older_item_count: 0,
    });
    await Promise.all([firstOlder, dupOlder]);

    const timeline = store.getState().sessionTurns.s1;
    expect(timeline.items).toEqual([
      { type: "turn", turnId: "t1" },
      { type: "turn", turnId: "t5" },
      { type: "turn", turnId: "t6" },
    ]);
    expect(timeline.lastSeqId).toBe(54);
    expect(timeline.oldestSeqId).toBe(10);
    expect(timeline.olderItemCount).toBe(0);
    expect(textOf(store, "t1")).toBe("old-a");
    expect(textOf(store, "t6")).toBe("live-a");
  });

  it("履歴の created_at_ms と取得中に届いたライブイベントの timestamp_ms を作業経過の時刻へ伝える", async () => {
    let resolveEvents!: (value: unknown) => void;
    const fake = fakeRpc({ "session.events": () => new Promise((resolve) => (resolveEvents = resolve)) });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(0));
    await flush();
    const loading = store.ensureSessionEvents("s1");

    store.onEnvelope({
      seq_id: 2,
      timestamp_ms: 95_000,
      event: { type: "agent_event", session_id: "s1", event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false } },
    });
    resolveEvents({
      events: [
        {
          ...persisted(1, { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "read", arguments_json: "{}" }),
          created_at_ms: 5_000,
        },
      ],
      has_more: false,
    });
    await loading;

    expect(store.getState().sessionTurns.s1.turns.t1.parts).toEqual([
      { kind: "tool", callId: "c1", startedAtMs: 5_000, updatedAtMs: 95_000 },
    ]);
  });

  it("ハイドレーション中に届いた封筒は完了後に適用する", async () => {
    let resolveWorkspaces!: (value: unknown) => void;
    const fake = fakeRpc({ "workspace.list": () => new Promise((resolve) => (resolveWorkspaces = resolve)) });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(3));
    expect(store.getState().connectionStatus).toBe("hydrating");

    store.onEnvelope(envelope(4, { type: "workspace_updated", workspace: { ...workspace, name: "renamed" } }));
    expect(store.getState().workspaces.w1).toBeUndefined();
    resolveWorkspaces({ workspaces: [workspace] });
    await flush();

    expect(store.getState().workspaces.w1.name).toBe("renamed");
    expect(store.getState().lastConfirmedSeqId).toBe(4);
  });

  it("接続先変更で seq_id 系列をリセットし、次の接続で再ハイドレーションする", async () => {
    const { store, calls } = await liveStore(9);
    store.onDisconnected();
    store.onSequenceReset();
    expect(store.resumeSeqId()).toBe(0);
    const before = calls.filter((c) => c.method === "workspace.list").length;

    store.onEnvelope(connected(2));
    await flush();
    expect(calls.filter((c) => c.method === "workspace.list").length).toBe(before + 1);
    expect(store.getState().lastConfirmedSeqId).toBe(2);
    // 取得済みだったセッションの会話も取り直す
    expect(calls.filter((c) => c.method === "session.events").length).toBe(2);
  });

  it("デーモン側の seq_id が巻き戻っていたら再ハイドレーションする", async () => {
    const { store, calls } = await liveStore(9);
    store.onDisconnected();
    store.onEnvelope(connected(3));
    await flush();
    expect(calls.filter((c) => c.method === "workspace.list")).toHaveLength(2);
    expect(store.getState().lastConfirmedSeqId).toBe(3);
  });

  it("Workspace / Session / Pty の状態変更イベントを即座に反映する", async () => {
    const { store } = await liveStore();
    const pty = {
      pty_id: "p1",
      workspace_id: "w1",
      cwd: "/work/repo",
      shell: "bash",
      cols: 80,
      rows: 24,
      alive: true,
      created_at_ms: 1,
    };
    store.onEnvelope(envelope(1, { type: "workspace_updated", workspace: { ...workspace, workspace_id: "w2", name: "b" } }));
    store.onEnvelope(envelope(2, { type: "session_updated", session: { ...session, status: "running" } }));
    store.onEnvelope(envelope(3, { type: "pty_updated", pty }));
    expect(store.getState().workspaceOrder).toEqual(["w1", "w2"]);
    expect(store.getState().sessions.s1.status).toBe("running");
    expect(store.getState().ptys.p1).toMatchObject({ exited: false });

    store.onEnvelope(envelope(4, { type: "pty_exited", pty_id: "p1", exit_code: 3 }));
    expect(store.getState().ptys.p1).toMatchObject({ exited: true, exitCode: 3, info: { alive: false } });

    store.onEnvelope(envelope(5, { type: "workspace_deleted", workspace_id: "w1" }));
    expect(store.getState().workspaceOrder).toEqual(["w2"]);
    expect(store.getState().activeWorkspaceId).toBe("w2");
  });

  it("未取得のセッションのイベントは保持せず、取得時に session.events から読み込む", async () => {
    const { store } = await liveStore();
    store.onEnvelope(agent(1, { kind: "text_delta", turn_id: "t1", delta: "x" }, "s9"));
    expect(store.getState().sessionTurns.s9).toBeUndefined();
    expect(store.getState().highestSeenSeqId).toBe(1);
  });

  it("ハイドレーション失敗時は受信封筒を適用せず seq_id を進めず、再接続で全量を取り直す", async () => {
    let fail = true;
    const fake = fakeRpc({
      "workspace.list": () => {
        if (fail) throw new Error("SQLITE_BUSY: database is locked at /home/dev/.nexum/nexum.db");
        return { workspaces: [workspace] };
      },
    });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(3));
    store.onEnvelope(envelope(4, { type: "workspace_updated", workspace: { ...workspace, name: "buffered" } }));
    await flush();
    expect(store.getState()).toMatchObject({
      hydrated: false,
      connectionStatus: "error",
      lastError: "処理に失敗しました。しばらく待ってから再度お試しください。",
      lastConfirmedSeqId: 0,
      highestSeenSeqId: 0,
    });
    expect(store.getState().workspaces.w1).toBeUndefined();

    // 失敗後に届いた状態変更・リプレイ完了も確定 seq_id を進めない
    store.onEnvelope(envelope(5, { type: "workspace_updated", workspace: { ...workspace, name: "late" } }));
    store.onEnvelope(envelope(5, { type: "replay_completed", replayed_count: 0, up_to_seq_id: 5 }));
    expect(store.getState()).toMatchObject({ lastConfirmedSeqId: 0, highestSeenSeqId: 0, connectionStatus: "error" });
    expect(store.getState().workspaces.w1).toBeUndefined();
    expect(store.resumeSeqId()).toBe(0);

    fail = false;
    store.onDisconnected();
    store.onEnvelope(connected(6));
    await flush();
    expect(store.getState()).toMatchObject({
      hydrated: true,
      connectionStatus: "live",
      lastError: null,
      lastConfirmedSeqId: 6,
    });
    expect(store.getState().workspaces.w1.name).toBe("repo");
  });

  it("リプレイ途中の切断後にデーモンが再起動して current_seq_id が適用済みより小さければ再ハイドレーションする", async () => {
    const { store, calls } = await liveStore();
    store.onEnvelope(agent(1, { kind: "text_delta", turn_id: "t1", delta: "A" }));
    store.onEnvelope(agent(2, { kind: "text_delta", turn_id: "t1", delta: "B" }));
    store.onDisconnected();
    store.onEnvelope(connected(6));
    store.onEnvelope(agent(3, { kind: "text_delta", turn_id: "t1", delta: "C" }));
    store.onEnvelope(agent(4, { kind: "text_delta", turn_id: "t1", delta: "D" }));
    store.onDisconnected();
    expect(store.getState()).toMatchObject({ lastConfirmedSeqId: 2, highestSeenSeqId: 4 });

    // 再起動後の系列は 3 まで: lastConfirmedSeqId 以上だが適用済みの 4 より小さい
    store.onEnvelope(connected(3));
    await flush();
    expect(calls.filter((c) => c.method === "workspace.list")).toHaveLength(2);
    expect(store.getState()).toMatchObject({
      isReplaying: false,
      connectionStatus: "live",
      lastConfirmedSeqId: 3,
      highestSeenSeqId: 3,
    });
  });

  it("WorkspaceDeleted で所属するセッション・会話・PTY・検索結果・worktree をまとめて取り除く", async () => {
    const pty = (ptyId: string, workspaceId: string) => ({
      pty_id: ptyId,
      workspace_id: workspaceId,
      cwd: "/work",
      shell: "bash",
      cols: 80,
      rows: 24,
      alive: true,
      created_at_ms: 1,
    });
    const hit = (sessionId: string, workspaceId: string) => ({
      session_id: sessionId,
      workspace_id: workspaceId,
      session_title: sessionId,
      turn_id: "t1",
      role: "user",
      snippet: "x",
      seq_id: 1,
      created_at_ms: 1,
    });
    const { store } = await liveStore(0, {
      "workspace.list": () => ({ workspaces: [workspace, { ...workspace, workspace_id: "w2", is_git_repo: false }] }),
      "session.list": () => ({ sessions: [session, { ...session, session_id: "s2", workspace_id: "w2" }] }),
      "pty.list": () => ({ ptys: [pty("p1", "w1"), pty("p2", "w2")] }),
      "session.search": () => ({ hits: [hit("s1", "w1"), hit("s2", "w2")] }),
    });
    await store.search("x");
    expect(store.getState().worktreesByWorkspace.w1).toEqual([]);

    store.onEnvelope(envelope(1, { type: "workspace_deleted", workspace_id: "w1" }));
    const state = store.getState();
    expect(Object.keys(state.sessions)).toEqual(["s2"]);
    expect(state.sessionTurns.s1).toBeUndefined();
    expect(Object.keys(state.ptys)).toEqual(["p2"]);
    expect(state.searchResults.map((h) => h.session_id)).toEqual(["s2"]);
    expect(state.worktreesByWorkspace.w1).toBeUndefined();
    expect(state.activeWorkspaceId).toBe("w2");

    // 削除後に届いた旧セッションのイベントで会話が復活しない
    store.onEnvelope(agent(2, { kind: "text_delta", turn_id: "t1", delta: "x" }));
    expect(store.getState().sessionTurns.s1).toBeUndefined();
  });

  it("saveLayout は RPC 完了前にメモリへ反映し、削除済みワークスペースには送らない", async () => {
    let resolveLayout!: (value: unknown) => void;
    const { store, calls } = await liveStore(0, {
      "workspace.update_layout": () => new Promise((resolve) => (resolveLayout = resolve)),
    });
    const saving = store.saveLayout("w1", '{"grid":1}');
    expect(store.getState().workspaces.w1.dock_layout_json).toBe('{"grid":1}');
    resolveLayout(workspace);
    await saving;

    await store.saveLayout("gone", "{}");
    expect(calls.filter((c) => c.method === "workspace.update_layout")).toHaveLength(1);
  });

  it("session.events の取得失敗をセッション単位のエラーとして保持し、再試行で取り直せる", async () => {
    let fail = true;
    const fake = fakeRpc({
      "session.events": () => {
        if (fail) throw new Error("invalid_params: unknown variant `foo`, expected one of `a`, `b`");
        return { events: [persisted(1, { kind: "text_delta", turn_id: "t1", delta: "ok" })], has_more: false };
      },
    });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(0));
    await flush();
    await store.ensureSessionEvents("s1");
    expect(store.getState().sessionLoadErrors.s1).toBe("処理に失敗しました。しばらく待ってから再度お試しください。");
    expect(store.getState().sessionTurns.s1).toBeUndefined();

    fail = false;
    await store.ensureSessionEvents("s1");
    expect(store.getState().sessionLoadErrors.s1).toBeUndefined();
    expect(textOf(store)).toBe("ok");
  });

  it("再ハイドレーションで worktree・検索結果を初期化し、存在しなくなったセッションの会話は取り直さない", async () => {
    let sessions = [session];
    const { store, calls } = await liveStore(5, {
      "session.list": () => ({ sessions }),
      "session.search": () => ({
        hits: [{ session_id: "s1", workspace_id: "w1", session_title: "", turn_id: "t1", role: "user", snippet: "", seq_id: 1, created_at_ms: 1 }],
      }),
    });
    await store.search("x");
    sessions = [];
    const before = calls.filter((c) => c.method === "session.events").length;
    store.onDisconnected();
    store.onEnvelope(connected(1));
    expect(store.getState()).toMatchObject({ searchQuery: "", searchResults: [], worktreesByWorkspace: {} });
    await flush();
    expect(calls.filter((c) => c.method === "session.events").length).toBe(before);
    expect(store.getState().sessionTurns).toEqual({});
  });
});

function attention(id: string, overrides: Partial<AttentionItem> = {}): AttentionItem {
  return {
    attention_id: id,
    workspace_id: "w1",
    session_id: "s1",
    kind: "tool_approval",
    status: "pending",
    title: id,
    options: [],
    blocked_downstream_count: 0,
    created_at_ms: 10,
    ...overrides,
  };
}

const graph: CanvasGetGraphResult = {
  workspace_id: "w1",
  nodes: [
    {
      node_id: "n1",
      node_type: "session",
      session_id: "s1",
      title: "Session 1",
      tone: "running",
      session_status: "running",
      pending_attention_count: 0,
    },
  ],
  edges: [],
  layout: { workspace_id: "w1", positions: { n1: { x: 1, y: 2 } }, updated_at_ms: 1 },
};

describe("CoreStore: 要対応・Canvas・下書き", () => {
  it("ハイドレーションで attention.list を取得し、Created / Updated を seq_id で冪等に適用する", async () => {
    const { store } = await liveStore(0, { "attention.list": () => ({ items: [attention("a0")] }) });
    expect(Object.keys(store.getState().attentionItems)).toEqual(["a0"]);

    store.onEnvelope(envelope(1, { type: "attention_created", item: attention("a1") }));
    store.onEnvelope(envelope(2, { type: "attention_updated", item: attention("a1", { status: "resolved" }) }));
    // 重複・古い seq_id の封筒で状態が巻き戻らない
    store.onEnvelope(envelope(1, { type: "attention_created", item: attention("a1") }));
    expect(store.getState().attentionItems.a1.status).toBe("resolved");
    expect(selectPendingAttentionCount(store.getState())).toBe(1);
    expect(store.getState().highestSeenSeqId).toBe(2);
  });

  it("Pending 優先 → blocked_downstream_count 降順 → created_at_ms 昇順 → attention_id 昇順で並べ、同じ状態には同一参照を返す", async () => {
    const { store } = await liveStore();
    const items = [
      attention("done", { status: "resolved", blocked_downstream_count: 9 }),
      attention("b-late", { created_at_ms: 20 }),
      attention("b-early", { created_at_ms: 5 }),
      attention("c", { created_at_ms: 5 }),
      attention("top", { blocked_downstream_count: 3, created_at_ms: 99 }),
    ];
    items.forEach((item, index) => store.onEnvelope(envelope(index + 1, { type: "attention_created", item })));
    const state = store.getState();
    expect(selectSortedAttentionItems(state).map((item) => item.attention_id)).toEqual([
      "top",
      "b-early",
      "c",
      "b-late",
      "done",
    ]);
    expect(selectSortedAttentionItems(state)).toBe(selectSortedAttentionItems(store.getState()));
  });

  it("resolveAttention / dismissAttention は結果の項目で更新する", async () => {
    const { store, calls } = await liveStore(0, {
      "attention.list": () => ({ items: [attention("a1"), attention("a2")] }),
      "attention.resolve": () => ({ item: attention("a1", { status: "resolved" }) }),
      "attention.dismiss": () => ({ item: attention("a2", { status: "dismissed" }) }),
    });
    await store.resolveAttention("a1", { kind: "approve" });
    await store.dismissAttention("a2");
    expect(calls.find((c) => c.method === "attention.resolve")?.params).toEqual({
      attention_id: "a1",
      decision: { kind: "approve" },
    });
    expect(calls.find((c) => c.method === "attention.dismiss")?.params).toEqual({ attention_id: "a2" });
    expect(selectPendingAttentionCount(store.getState())).toBe(0);
  });

  it("CanvasLayoutUpdated を取得済みグラフへ反映し、saveCanvasLayout は非有限値を除いて送る", async () => {
    const { store, calls } = await liveStore(0, {
      "canvas.get_graph": () => graph,
      "canvas.save_layout": (params) => ({
        layout: { ...(params as { positions: object }), workspace_id: "w1", updated_at_ms: 9 },
      }),
    });
    // 未取得のワークスペースのレイアウト更新は無視する
    store.onEnvelope(envelope(1, { type: "canvas_layout_updated", layout: { ...graph.layout!, workspace_id: "w9" } }));
    expect(store.getState().canvasGraphs).toEqual({});

    await store.loadCanvasGraph("w1");
    store.onEnvelope(
      envelope(2, {
        type: "canvas_layout_updated",
        layout: { workspace_id: "w1", positions: { n1: { x: 5, y: 6 } }, updated_at_ms: 2 },
      }),
    );
    expect(store.getState().canvasGraphs.w1.layout?.positions.n1).toEqual({ x: 5, y: 6 });

    await store.saveCanvasLayout("w1", { n1: { x: 7, y: 8 }, bad: { x: Number.NaN, y: 0 } }, { x: 0, y: 0, zoom: 0 });
    expect(calls.find((c) => c.method === "canvas.save_layout")?.params).toEqual({
      workspace_id: "w1",
      positions: { n1: { x: 7, y: 8 } },
    });
    expect(store.getState().canvasGraphs.w1.layout).toMatchObject({ positions: { n1: { x: 7, y: 8 } }, updated_at_ms: 9 });

    store.onEnvelope(envelope(3, { type: "workspace_deleted", workspace_id: "w1" }));
    await store.saveCanvasLayout("w1", { n1: { x: 1, y: 1 } });
    expect(calls.filter((c) => c.method === "canvas.save_layout")).toHaveLength(1);
  });

  it("saveCanvasLayout は先行保存の遅延応答で後続保存の結果を上書きしない", async () => {
    const resolvers: (() => void)[] = [];
    const { store } = await liveStore(0, {
      "canvas.get_graph": () => graph,
      "canvas.save_layout": (params) =>
        new Promise((resolve) =>
          resolvers.push(() =>
            resolve({ layout: { ...(params as { positions: object }), workspace_id: "w1", updated_at_ms: resolvers.length } }),
          ),
        ),
    });
    await store.loadCanvasGraph("w1");
    const first = store.saveCanvasLayout("w1", { n1: { x: 1, y: 1 } });
    const second = store.saveCanvasLayout("w1", { n1: { x: 2, y: 2 } });
    await Promise.resolve();
    resolvers[1]();
    await second;
    resolvers[0]();
    await first;
    expect(store.getState().canvasGraphs.w1.layout?.positions.n1).toEqual({ x: 2, y: 2 });
  });

  it("sessionDrafts をビュー切替後も保持し、空文字で取り除く", async () => {
    const { store } = await liveStore();
    store.setSessionDraft("s1", "draft text");
    store.setActiveView("canvas");
    store.setActiveView("dock");
    expect(store.getState()).toMatchObject({ activeView: "dock", sessionDrafts: { s1: "draft text" } });
    store.setSessionDraft("s1", "");
    expect(store.getState().sessionDrafts).toEqual({});
  });

  it("WorkspaceDeleted で attentionItems / canvasGraphs / sessionDrafts を一括清掃し、遅れて届いた要対応を復活させない", async () => {
    const other = { ...workspace, workspace_id: "w2", name: "other" };
    const otherSession = { ...session, session_id: "s2", workspace_id: "w2" };
    const { store } = await liveStore(0, {
      "workspace.list": () => ({ workspaces: [workspace, other] }),
      "session.list": () => ({ sessions: [session, otherSession] }),
      "attention.list": () => ({
        items: [attention("a1"), attention("a2", { workspace_id: "w2", session_id: "s2" })],
      }),
      "canvas.get_graph": (params) => ({ ...graph, workspace_id: (params as { workspace_id: string }).workspace_id }),
    });
    await store.loadCanvasGraph("w1");
    await store.loadCanvasGraph("w2");
    store.setSessionDraft("s1", "lost");
    store.setSessionDraft("s2", "kept");

    store.onEnvelope(envelope(1, { type: "workspace_deleted", workspace_id: "w1" }));
    const state = store.getState();
    expect(Object.keys(state.attentionItems)).toEqual(["a2"]);
    expect(Object.keys(state.canvasGraphs)).toEqual(["w2"]);
    expect(state.sessionDrafts).toEqual({ s2: "kept" });

    store.onEnvelope(envelope(2, { type: "attention_updated", item: attention("a1") }));
    expect(store.getState().attentionItems.a1).toBeUndefined();
  });
});

function harness(name: string, overrides: Partial<HarnessSummary> = {}): HarnessSummary {
  return { name, display_name: name, description: "", scope: "workspace", has_workflow: false, roles: [], ...overrides };
}

function run(id: string, overrides: Partial<WorkflowRunDetail> = {}): WorkflowRunDetail {
  return {
    workflow_run_id: id,
    workspace_id: "w1",
    harness_name: "default",
    workflow_id: "pipeline",
    display_name: "Pipeline",
    goal_prompt: "goal",
    status: "running",
    stages: [],
    created_at_ms: 1,
    updated_at_ms: 1,
    ...overrides,
  };
}

const keyStatus = (configured: boolean, updated?: number): ProviderKeyStatus => ({
  provider_id: "openai",
  display_name: "OpenAI",
  auth_scheme: "keyring_api_key",
  configured,
  ...(updated === undefined ? {} : { updated_at_ms: updated }),
});

describe("CoreStore M3 状態", () => {
  const m3Handlers: Handlers = {
    "harness.list": () => ({ harnesses: [harness("default", { scope: "builtin" })], providers: [] }),
    "workflow.list": () => ({ runs: [run("r1")] }),
  };

  it("harness_updated / harness_deleted を seq_id 冪等に適用し、未取得ワークスペースへは反映しない", async () => {
    const { store } = await liveStore(1, m3Handlers);
    await store.loadHarnesses("w1");
    const updated = envelope(2, { type: "harness_updated", workspace_id: "w1", summary: harness("custom") });
    store.onEnvelope(updated);
    store.onEnvelope(updated);
    store.onEnvelope(envelope(3, { type: "harness_updated", workspace_id: "w2", summary: harness("other") }));
    expect(store.getState().harnessesByWorkspace.w1.map((h) => h.name)).toEqual(["default", "custom"]);
    expect(store.getState().harnessesByWorkspace.w2).toBeUndefined();

    store.onEnvelope(envelope(4, { type: "harness_deleted", workspace_id: "w1", name: "custom" }));
    // 組み込み定義は harness_deleted で消さない。
    store.onEnvelope(envelope(5, { type: "harness_deleted", workspace_id: "w1", name: "default" }));
    // seq_id が逆行した封筒は無視する。
    store.onEnvelope(envelope(3, { type: "harness_updated", workspace_id: "w1", summary: harness("stale") }));
    expect(store.getState().harnessesByWorkspace.w1.map((h) => h.name)).toEqual(["default"]);
  });

  it("harness_deleted でワークスペース定義が消えたら一覧を取り直して同名の組み込み定義を復帰させ、リプレイ中は完了後に取り直す", async () => {
    let listed = [harness("default")];
    const { store, calls } = await liveStore(1, {
      ...m3Handlers,
      "harness.list": () => ({ harnesses: listed, providers: [] }),
    });
    const listCalls = () => calls.filter((c) => c.method === "harness.list").length;
    await store.loadHarnesses("w1");
    listed = [harness("default", { scope: "builtin" })];
    store.onEnvelope(envelope(2, { type: "harness_deleted", workspace_id: "w1", name: "default" }));
    expect(store.getState().harnessesByWorkspace.w1).toEqual([]);
    await flush();
    expect(listCalls()).toBe(2);
    expect(store.getState().harnessesByWorkspace.w1).toEqual([harness("default", { scope: "builtin" })]);

    // 組み込み定義しか残っていなければ取り直さない。
    store.onEnvelope(envelope(3, { type: "harness_deleted", workspace_id: "w1", name: "default" }));
    await flush();
    expect(listCalls()).toBe(2);

    store.onEnvelope(envelope(4, { type: "harness_updated", workspace_id: "w1", summary: harness("custom") }));
    store.onDisconnected();
    store.onEnvelope(connected(6));
    expect(store.getState().isReplaying).toBe(true);
    store.onEnvelope(envelope(5, { type: "harness_deleted", workspace_id: "w1", name: "custom" }));
    await flush();
    expect(listCalls()).toBe(2);
    store.onEnvelope(envelope(6, { type: "replay_completed", replayed_count: 1, up_to_seq_id: 6 }));
    await flush();
    expect(listCalls()).toBe(3);
  });

  it("loadHarnesses は先行要求の遅延応答と切断前の応答で一覧を上書きしない", async () => {
    const pending: ((value: unknown) => void)[] = [];
    const { store } = await liveStore(1, {
      "harness.list": () => new Promise((resolve) => pending.push(resolve)),
    });
    const first = store.loadHarnesses("w1");
    const second = store.loadHarnesses("w1");
    pending[1]({ harnesses: [harness("new")], providers: [] });
    await second;
    pending[0]({ harnesses: [harness("old")], providers: [] });
    await first;
    expect(store.getState().harnessesByWorkspace.w1.map((h) => h.name)).toEqual(["new"]);

    const stale = store.loadHarnesses("w1");
    store.onDisconnected();
    pending[2]({ harnesses: [harness("stale")], providers: [] });
    await stale;
    expect(store.getState().harnessesByWorkspace.w1.map((h) => h.name)).toEqual(["new"]);
  });

  it("再ハイドレーションでプロバイダプリセットとキー状態を初期化する", async () => {
    const { store } = await liveStore(5, {
      "harness.list": () => ({ harnesses: [], providers: [{ provider_id: "openai" }] }),
      "secret.list_provider_keys": () => ({ providers: [keyStatus(true, 1)], backend_available: true, backend_reason: "x" }),
    });
    await store.loadHarnesses("w1");
    await store.loadProviderKeys();
    expect(store.getState().providerKeyStatuses).toHaveLength(1);

    store.onDisconnected();
    store.onEnvelope(connected(1));
    await flush();
    expect(store.getState()).toMatchObject({
      hydrated: true,
      providerPresets: [],
      providerKeyStatuses: [],
      providerKeyBackendAvailable: false,
    });
    expect(store.getState().providerKeyBackendReason).toBeUndefined();
  });

  it("provider_key_updated を上書き適用し、登録したキー文字列をストアに残さない", async () => {
    const { store, calls } = await liveStore(1, {
      "secret.list_provider_keys": () => ({ providers: [keyStatus(false)], backend_available: true }),
      "secret.set_provider_key": () => ({ status: keyStatus(true, 10) }),
    });
    await store.loadProviderKeys();
    expect(store.getState().providerKeyBackendAvailable).toBe(true);
    await store.setProviderKey("openai", "sk-test-secret");
    expect(calls.find((c) => c.method === "secret.set_provider_key")?.params).toEqual({
      provider_id: "openai",
      api_key: "sk-test-secret",
    });
    expect(JSON.stringify(store.getState())).not.toContain("sk-test-secret");
    expect(store.getState().providerKeyStatuses).toEqual([keyStatus(true, 10)]);

    store.onEnvelope(envelope(2, { type: "provider_key_updated", status: keyStatus(false, 20) }));
    store.onEnvelope(envelope(2, { type: "provider_key_updated", status: keyStatus(true, 30) }));
    expect(store.getState().providerKeyStatuses).toEqual([keyStatus(false, 20)]);
  });

  it("workflow_run_updated を実行単位で統合し、古い更新では戻さず、ワークスペース削除で破棄する", async () => {
    const { store, calls } = await liveStore(1, m3Handlers);
    expect(calls.some((c) => c.method === "workflow.list")).toBe(true);
    expect(store.getState().workflowRunsByWorkspace.w1.map((r) => r.workflow_run_id)).toEqual(["r1"]);
    expect(selectActiveWorkflowRunCount(store.getState())).toBe(1);

    store.onEnvelope(envelope(2, { type: "workflow_run_updated", run: run("r1", { status: "completed", updated_at_ms: 5 }) }));
    store.onEnvelope(envelope(3, { type: "workflow_run_updated", run: run("r2", { created_at_ms: 9, updated_at_ms: 9 }) }));
    store.onEnvelope(envelope(4, { type: "workflow_run_updated", run: run("r1", { status: "running", updated_at_ms: 4 }) }));
    store.onEnvelope(envelope(5, { type: "workflow_run_updated", run: run("x", { workspace_id: "w2" }) }));
    const runs = store.getState().workflowRunsByWorkspace;
    expect(runs.w1.map((r) => [r.workflow_run_id, r.status])).toEqual([
      ["r2", "running"],
      ["r1", "completed"],
    ]);
    expect(runs.w2).toBeUndefined();
    expect(selectActiveWorkflowRunCount(store.getState())).toBe(1);

    store.onEnvelope(envelope(6, { type: "workspace_deleted", workspace_id: "w1" }));
    expect(store.getState().workflowRunsByWorkspace).toEqual({});
  });

  it("系列が巻き戻った再ハイドレーションでハーネス・ワークフロー状態を取り直し、失敗時は hydrated を落とす", async () => {
    let failList = false;
    const { store } = await liveStore(5, {
      ...m3Handlers,
      "workspace.list": () => {
        if (failList) throw new Error("boom");
        return { workspaces: [workspace] };
      },
    });
    await store.loadHarnesses("w1");
    expect(store.getState().harnessesByWorkspace.w1).toHaveLength(1);

    failList = true;
    store.onDisconnected();
    store.onEnvelope(connected(1));
    await flush();
    expect(store.getState()).toMatchObject({ hydrated: false, connectionStatus: "error", harnessesByWorkspace: {} });
    expect(store.getState().workflowRunsByWorkspace).toEqual({});
  });
});

describe("CoreStore（M4 リモート・リース・DB）", () => {
  const queue = (epoch: number) => ({
    target_id: "t1",
    os_user: "deploy",
    current_fencing_epoch: epoch,
    active_leases: [lease("l1")],
    queued_leases: [],
  });

  it("7 種の M4 イベントを seq_id で冪等に適用し、逆順・重複の封筒を無視する", async () => {
    const { store } = await liveStore(0, { "db.profile.list": () => ({ profiles: [] }) });
    await store.loadDbProfiles("w1");
    const events: DaemonEvent[] = [
      { type: "remote_target_updated", target: target("t1") },
      { type: "lease_updated", lease: lease("l1") },
      { type: "lease_queue_updated", queue: queue(3) },
      { type: "remote_audit_logged", entry: auditLog("a1") },
      { type: "db_profile_updated", profile: dbProfile("p1") },
    ];
    events.forEach((event, i) => store.onEnvelope(envelope(i + 1, event)));
    const once = store.getState();
    events.forEach((event, i) => store.onEnvelope(envelope(i + 1, event)));
    store.onEnvelope(envelope(3, { type: "lease_queue_updated", queue: queue(99) }));
    expect(store.getState()).toBe(once);
    expect(once).toMatchObject({
      remoteTargets: [target("t1")],
      leases: [lease("l1")],
      leaseQueuesByKey: { "t1::deploy": queue(3) },
      remoteAuditLogs: [auditLog("a1")],
      dbProfilesByWorkspace: { w1: [dbProfile("p1")] },
      highestSeenSeqId: 5,
    });

    store.onEnvelope(envelope(6, { type: "lease_updated", lease: lease("l1", { state: "revoked", updated_at_ms: 2 }) }));
    store.onEnvelope(envelope(7, { type: "remote_target_deleted", target_id: "t1" }));
    store.onEnvelope(envelope(8, { type: "db_profile_deleted", workspace_id: "w1", profile_id: "p1" }));
    expect(store.getState()).toMatchObject({
      remoteTargets: [],
      leases: [],
      leaseQueuesByKey: {},
      remoteAuditLogs: [auditLog("a1")],
      dbProfilesByWorkspace: { w1: [] },
    });
  });

  it("未取得ワークスペースの db_profile_updated は一覧を作らず、終了済みリースは更新の新しい方を残す", async () => {
    const { store } = await liveStore(0, { "lease.list": () => ({ leases: [lease("l1", { updated_at_ms: 1 })] }) });
    store.onEnvelope(envelope(1, { type: "db_profile_updated", profile: dbProfile("p1") }));
    expect(store.getState().dbProfilesByWorkspace).toEqual({});

    // 一覧取得中に届いた終了イベントを、古い一覧で稼働中へ戻さない。
    store.onEnvelope(envelope(2, { type: "lease_updated", lease: lease("l1", { state: "revoked", updated_at_ms: 5 }) }));
    await store.loadLeases();
    expect(store.getState().leases).toEqual([lease("l1", { state: "revoked", updated_at_ms: 5 })]);
  });

  it(`監査ログは作成の新しい順に最大 ${REMOTE_AUDIT_LIMIT} 件まで保持する`, async () => {
    const { store } = await liveStore();
    for (let i = 1; i <= REMOTE_AUDIT_LIMIT + 5; i++) {
      store.onEnvelope(envelope(i, { type: "remote_audit_logged", entry: auditLog(`a${i}`, { created_at_ms: i }) }));
    }
    const logs = store.getState().remoteAuditLogs;
    expect(logs).toHaveLength(REMOTE_AUDIT_LIMIT);
    expect(logs[0].audit_id).toBe(`a${REMOTE_AUDIT_LIMIT + 5}`);
    expect(logs.at(-1)!.audit_id).toBe("a6");
  });

  it("再ハイドレーションで M4 状態をすべて取り直し前の状態へリセットする", async () => {
    const { store } = await liveStore(0, {
      "remote.preset.list": () => ({ presets: [{ preset_id: "gcp-iap" }] }),
      "db.profile.list": () => ({ profiles: [dbProfile("p1")] }),
    });
    await store.loadCloudPresets();
    await store.loadDbProfiles("w1");
    store.onEnvelope(envelope(1, { type: "remote_target_updated", target: target("t1") }));
    store.onEnvelope(envelope(2, { type: "lease_updated", lease: lease("l1") }));
    store.onEnvelope(envelope(3, { type: "lease_queue_updated", queue: queue(3) }));
    store.onEnvelope(envelope(4, { type: "remote_audit_logged", entry: auditLog("a1") }));
    expect(store.getState().cloudPresets).toHaveLength(1);

    store.onDisconnected();
    // デーモン再起動で seq_id が巻き戻ると全量を取り直す。
    store.onEnvelope(connected(0));
    await flush();
    expect(store.getState()).toMatchObject({
      hydrated: true,
      cloudPresets: [],
      remoteTargets: [],
      leases: [],
      leaseQueuesByKey: {},
      remoteAuditLogs: [],
      dbProfilesByWorkspace: {},
    });
  });

  it("ワークスペース削除で DB プロファイルと限定ターゲット（リース・待機列・監査ログ）を整理し、遅延イベントで復活させない", async () => {
    const { store } = await liveStore(0, { "db.profile.list": () => ({ profiles: [dbProfile("p1")] }) });
    await store.loadDbProfiles("w1");
    const global = target("tg", { workspace_id: undefined });
    store.onEnvelope(envelope(1, { type: "remote_target_updated", target: target("t1") }));
    store.onEnvelope(envelope(2, { type: "remote_target_updated", target: global }));
    store.onEnvelope(envelope(3, { type: "lease_updated", lease: lease("l1") }));
    store.onEnvelope(
      envelope(4, { type: "lease_updated", lease: lease("lg", { key: { target_id: "tg", os_user: "deploy", scope: "*" } }) }),
    );
    store.onEnvelope(envelope(5, { type: "lease_queue_updated", queue: queue(3) }));
    store.onEnvelope(envelope(6, { type: "remote_audit_logged", entry: auditLog("a1") }));
    store.onEnvelope(envelope(7, { type: "remote_audit_logged", entry: auditLog("a2", { target_id: "tg" }) }));

    store.onEnvelope(envelope(8, { type: "workspace_deleted", workspace_id: "w1" }));
    store.onEnvelope(envelope(9, { type: "remote_target_updated", target: target("t1", { updated_at_ms: 9 }) }));
    store.onEnvelope(envelope(10, { type: "db_profile_updated", profile: dbProfile("p2") }));
    const state = store.getState();
    expect(state.remoteTargets).toEqual([global]);
    expect(state.leases.map((l) => l.lease_id)).toEqual(["lg"]);
    expect(state.leaseQueuesByKey).toEqual({});
    expect(state.remoteAuditLogs.map((a) => a.audit_id)).toEqual(["a2"]);
    expect(state.dbProfilesByWorkspace).toEqual({});
  });

  it("先行する remote.target.list の遅延応答で一覧を巻き戻さず、他ワークスペース限定のターゲットは残す", async () => {
    const first = deferred<{ targets: ReturnType<typeof target>[] }>();
    let call = 0;
    const { store } = await liveStore(0, {
      "remote.target.list": () => (++call === 1 ? first.promise : { targets: [target("t2")] }),
    });
    store.onEnvelope(envelope(1, { type: "remote_target_updated", target: target("t1") }));
    store.onEnvelope(envelope(2, { type: "remote_target_updated", target: target("tg", { workspace_id: undefined }) }));
    const stale = store.loadRemoteTargets("w1");
    await store.loadRemoteTargets("w1");
    first.resolve({ targets: [target("t1"), target("t3")] });
    await stale;
    expect(store.getState().remoteTargets.map((t) => t.target_id)).toEqual(["t2"]);
  });

  it("lease.list の取得中にイベント・取得で増えた稼働中リースを古い一覧で消さない", async () => {
    const listed = deferred<{ leases: ReturnType<typeof lease>[] }>();
    const { store } = await liveStore(0, {
      "lease.list": () => listed.promise,
      "lease.acquire": () => ({ lease: lease("l3"), token: { lease_id: "l3", lease_epoch: 3 } }),
    });
    store.onEnvelope(envelope(1, { type: "lease_updated", lease: lease("l0") }));
    const loading = store.loadLeases();
    store.onEnvelope(envelope(2, { type: "lease_updated", lease: lease("l2") }));
    await store.acquireLease({ target_id: "t1", holder_label: "test" });
    listed.resolve({ leases: [lease("l1")] });
    await loading;
    expect(store.getState().leases.map((l) => l.lease_id).sort()).toEqual(["l1", "l2", "l3"]);
  });
});

describe("CoreStore（セッション引継ぎ）", () => {
  const created: WorkspaceRecord = { ...workspace, workspace_id: "w2", name: "new-app", root_path: "/work/new-app", is_git_repo: false };
  const handed: SessionSummary = { ...session, session_id: "s-handed", workspace_id: "w2", title: "Handed over" };
  const result = (ws: WorkspaceRecord, s: SessionSummary, workspaceCreated: boolean) => ({
    import_record: {},
    session: s,
    workspace: ws,
    workspace_created: workspaceCreated,
    continuation_mode: "direct_handover",
  });

  it("ワークスペース 0 件から自動作成された WS とセッションを即時反映してアクティブにし、後続イベントでも重複しない", async () => {
    const { store } = await liveStore(0, {
      "workspace.list": () => ({ workspaces: [] }),
      "session.list": () => ({ sessions: [] }),
      "import.execute": () => result(created, handed, true),
    });
    expect(store.getState().activeWorkspaceId).toBeNull();

    const imported = await store.importSession({ source_kind: "codex", source_path: "/logs/a.jsonl", source_session_key: "k" });
    expect(imported.workspace_created).toBe(true);
    let state = store.getState();
    expect(state.activeWorkspaceId).toBe("w2");
    expect(state.workspaceOrder).toEqual(["w2"]);
    expect(state.sessions["s-handed"]).toEqual(handed);

    store.onEnvelope(envelope(1, { type: "workspace_updated", workspace: created }));
    store.onEnvelope(envelope(2, { type: "session_imported", import_record: {} as never, session: handed }));
    state = store.getState();
    expect(state.workspaceOrder).toEqual(["w2"]);
    expect(Object.keys(state.sessions)).toEqual(["s-handed"]);
  });

  it("既存のアクティブ WS を上書きせず、新規・既存 WS とセッションを冪等に反映する", async () => {
    const existing: WorkspaceRecord = { ...workspace, workspace_id: "w3", name: "other", root_path: "/work/other" };
    const other: SessionSummary = { ...session, session_id: "s-other", workspace_id: "w3", title: "Other" };
    const { store, calls } = await liveStore(0, {
      "workspace.list": () => ({ workspaces: [workspace, existing] }),
      "import.execute": (params) =>
        (params as { source_session_key: string }).source_session_key === "new"
          ? result(created, handed, true)
          : result(existing, other, false),
    });
    expect(store.getState().activeWorkspaceId).toBe("w1");
    const before = calls.length;

    await store.importSession({ source_kind: "cursor", source_path: "/db/state.vscdb", source_session_key: "new" });
    await store.importSession({ source_kind: "cursor", source_path: "/db/state.vscdb", source_session_key: "old" });
    await store.importSession({ source_kind: "cursor", source_path: "/db/state.vscdb", source_session_key: "old" });
    const state = store.getState();
    expect(state.activeWorkspaceId).toBe("w1");
    expect(state.workspaceOrder).toEqual(["w1", "w3", "w2"]);
    expect(state.sessions["s-handed"]).toEqual(handed);
    expect(state.sessions["s-other"]).toEqual(other);
    // 非 Git の新規 WS・既存 WS への割当では worktree 一覧を取りに行かない。
    expect(calls.slice(before).map((c) => c.method)).toEqual(["import.execute", "import.execute", "import.execute"]);
  });

  it("WorkspaceUpdated / SessionImported が RPC 応答より先に届いても重複・欠落しない", async () => {
    const pending = deferred<ReturnType<typeof result>>();
    const { store } = await liveStore(0, { "import.execute": () => pending.promise });
    const importing = store.importSession({ source_kind: "codex", source_path: "/logs/a.jsonl", source_session_key: "k" });
    store.onEnvelope(envelope(1, { type: "workspace_updated", workspace: created }));
    store.onEnvelope(envelope(2, { type: "session_imported", import_record: {} as never, session: handed }));
    pending.resolve(result(created, handed, true));
    await importing;
    const state = store.getState();
    expect(state.activeWorkspaceId).toBe("w1");
    expect(state.workspaceOrder).toEqual(["w1", "w2"]);
    expect(state.workspaces.w2).toEqual(created);
    expect(Object.keys(state.sessions).sort()).toEqual(["s-handed", "s1"]);
  });
});

describe("CoreStore v1.5: プロジェクト・並べ替え・待機キュー・ライブイベント", () => {
  const project = (id: string, sortOrder: number, extra: Partial<ProjectRecord> = {}): ProjectRecord => ({
    project_id: id,
    name: `Project ${id}`,
    sort_order: sortOrder,
    is_collapsed: false,
    created_at_ms: 1,
    updated_at_ms: 1,
    ...extra,
  });
  const w2: WorkspaceRecord = { ...workspace, workspace_id: "w2", name: "other", sort_order: 1 };
  const s2: SessionSummary = { ...session, session_id: "s2", title: "Session 2", project_id: "p1" };

  it("ハイドレーションで project.list を sort_order 順に取得し、未対応デーモンでは空一覧で同期を続ける", async () => {
    const { store } = await liveStore(0, { "project.list": () => ({ projects: [project("p2", 1), project("p1", 0)] }) });
    expect(store.getState().projects.map((p) => p.project_id)).toEqual(["p1", "p2"]);

    const fallback = await liveStore(0, { "project.list": () => Promise.reject(new Error("method not found")) });
    expect(fallback.store.getState()).toMatchObject({ projects: [], hydrated: true, connectionStatus: "live" });
  });

  it("project_updated / projects_reordered / project_deleted を反映し、削除時は所属セッションを「プロジェクトなし」へ移す", async () => {
    const { store } = await liveStore(0, {
      "project.list": () => ({ projects: [project("p1", 0)] }),
      "session.list": () => ({ sessions: [session, s2] }),
    });
    store.onEnvelope(envelope(1, { type: "project_updated", project: project("p0", -1, { name: "first" }) }));
    expect(store.getState().projects.map((p) => p.project_id)).toEqual(["p0", "p1"]);
    store.onEnvelope(envelope(2, { type: "projects_reordered", projects: [project("p0", 1), project("p1", 0)] }));
    expect(store.getState().projects.map((p) => p.project_id)).toEqual(["p1", "p0"]);

    store.onEnvelope(envelope(3, { type: "project_deleted", project_id: "p1", unassigned_session_ids: ["s2"] }));
    expect(store.getState().projects.map((p) => p.project_id)).toEqual(["p0"]);
    expect(store.getState().sessions.s2.project_id).toBeUndefined();
  });

  it("workspaces_reordered / sessions_reordered / session_deleted / pty_deleted を反映する", async () => {
    const pty = { pty_id: "pt1", workspace_id: "w1", shell: "bash", cwd: "/work/repo", cols: 80, rows: 24, alive: true, created_at_ms: 1 };
    const { store } = await liveStore(0, {
      "workspace.list": () => ({ workspaces: [workspace, w2] }),
      "session.list": () => ({ sessions: [session, s2] }),
      "pty.list": () => ({ ptys: [pty] }),
    });
    store.setSessionDraft("s2", "draft");
    store.enqueuePrompt("s2", { id: "q1", prompt: "next", createdAtMs: 1 });

    store.onEnvelope(envelope(1, { type: "workspaces_reordered", workspaces: [{ ...workspace, sort_order: 1 }, { ...w2, sort_order: 0 }] }));
    expect(store.getState().workspaceOrder).toEqual(["w2", "w1"]);
    expect(store.getState().workspaces.w1.sort_order).toBe(1);

    store.onEnvelope(
      envelope(2, {
        type: "sessions_reordered",
        scope: "workspace",
        workspace_id: "w1",
        orders: [{ session_id: "s2", sort_order: 0, project_sort_order: 3 }, { session_id: "gone", sort_order: 1, project_sort_order: 0 }],
      }),
    );
    expect(store.getState().sessions.s2).toMatchObject({ sort_order: 0, project_sort_order: 3 });
    expect(store.getState().sessions.gone).toBeUndefined();

    store.onEnvelope(envelope(3, { type: "session_deleted", session_id: "s2", workspace_id: "w1" }));
    store.onEnvelope(envelope(4, { type: "pty_deleted", pty_id: "pt1", workspace_id: "w1" }));
    const state = store.getState();
    expect(state.sessions.s2).toBeUndefined();
    expect(state.sessionDrafts.s2).toBeUndefined();
    expect(state.queuedPrompts.s2).toBeUndefined();
    expect(state.ptys.pt1).toBeUndefined();
  });

  it("プロジェクト・ワークスペース・セッション・PTY の操作を RPC へ送り、結果でストアを更新する", async () => {
    const pty = { pty_id: "pt1", workspace_id: "w1", shell: "bash", cwd: "/work/repo", cols: 80, rows: 24, alive: true, created_at_ms: 1 };
    const { store, calls } = await liveStore(0, {
      "workspace.list": () => ({ workspaces: [workspace, w2] }),
      "session.list": () => ({ sessions: [session, s2] }),
      "pty.list": () => ({ ptys: [pty] }),
      "project.list": () => ({ projects: [project("p1", 0)] }),
      "project.create": (params) => project("p2", 1, params as Partial<ProjectRecord>),
      "project.update": () => project("p2", 1, { name: "renamed", is_collapsed: true }),
      "project.delete": () => ({ deleted: true, unassigned_session_ids: ["s2"] }),
      "project.reorder": () => ({ projects: [project("p2", 0, { name: "renamed" }), project("p1", 1)] }),
      "workspace.update": () => ({ ...workspace, name: "renamed-ws", is_collapsed: true }),
      "workspace.reorder": () => ({ workspaces: [{ ...w2, sort_order: 0 }, { ...workspace, sort_order: 1 }] }),
      "session.update": () => ({ ...session, title: "renamed", project_id: "p1" }),
      "session.set_completed": () => ({ session: { ...session, completed_at_ms: 9 } }),
      "session.reorder": () => ({ updated: [{ session_id: "s1", sort_order: 5, project_sort_order: 6 }] }),
      "session.delete": () => ({ deleted: true }),
      "pty.delete": () => ({ deleted: true }),
    });

    await store.createProject({ name: "New", color: "#10B981" });
    await store.updateProject({ project_id: "p2", name: "renamed", update_color: false, update_description: false, is_collapsed: true });
    await store.reorderProjects(["p2", "p1"]);
    expect(store.getState().projects.map((p) => [p.project_id, p.name])).toEqual([["p2", "renamed"], ["p1", "Project p1"]]);
    await store.deleteProject("p1");
    expect(store.getState().projects.map((p) => p.project_id)).toEqual(["p2"]);
    expect(store.getState().sessions.s2.project_id).toBeUndefined();

    await store.updateWorkspace({ workspace_id: "w1", name: "renamed-ws", is_collapsed: true });
    expect(store.getState().workspaces.w1).toMatchObject({ name: "renamed-ws", is_collapsed: true });
    await store.reorderWorkspaces(["w2", "w1"]);
    expect(store.getState().workspaceOrder).toEqual(["w2", "w1"]);

    await store.updateSession({ session_id: "s1", title: "renamed", update_project: true, project_id: "p1", update_model: false, update_reasoning_effort: false });
    expect(store.getState().sessions.s1).toMatchObject({ title: "renamed", project_id: "p1" });
    await store.setSessionCompleted("s1", true);
    expect(store.getState().sessions.s1.completed_at_ms).toBe(9);
    await store.reorderSessions({ scope: "workspace", workspace_id: "w1", session_ids: ["s1"] });
    expect(store.getState().sessions.s1).toMatchObject({ sort_order: 5, project_sort_order: 6 });
    await store.deleteSession("s2", true);
    expect(store.getState().sessions.s2).toBeUndefined();
    await store.deletePty("pt1", true);
    expect(store.getState().ptys.pt1).toBeUndefined();

    const sent = (method: string) => calls.find((c) => c.method === method)?.params;
    expect(sent("project.create")).toEqual({ name: "New", color: "#10B981" });
    expect(sent("workspace.reorder")).toEqual({ workspace_ids: ["w2", "w1"] });
    expect(sent("session.set_completed")).toEqual({ session_id: "s1", completed: true });
    expect(sent("session.delete")).toEqual({ session_id: "s2", force_stop: true });
    expect(sent("pty.delete")).toEqual({ pty_id: "pt1", force_kill: true });
  });

  it("推論中待機キューを追加・更新・削除・先頭取り出しでき、空になったキューは保持しない", async () => {
    const { store } = await liveStore();
    store.enqueuePrompt("s1", { id: "q1", prompt: "first", createdAtMs: 1 });
    store.enqueuePrompt("s1", { id: "q2", prompt: "second", createdAtMs: 2 });
    store.updateQueuedPrompt("s1", "q2", { prompt: "edited" });
    expect(store.getState().queuedPrompts.s1.map((q) => q.prompt)).toEqual(["first", "edited"]);

    const before = store.getState();
    store.updateQueuedPrompt("s1", "missing", { prompt: "x" });
    store.removeQueuedPrompt("s1", "missing");
    expect(store.getState()).toBe(before);

    expect(store.shiftQueuedPrompt("s1")?.id).toBe("q1");
    store.removeQueuedPrompt("s1", "q2");
    expect(store.getState().queuedPrompts.s1).toBeUndefined();
    expect(store.shiftQueuedPrompt("s1")).toBeUndefined();
  });

  it("常駐キューランナーがパネル未マウント時も添付・reasoningEffortを保持して自動送出し、空キューではpausedをラッチしない", async () => {
    const sendCalls: unknown[] = [];
    const runningSession = { ...session, status: "running" as const };
    const { store } = await liveStore(0, {
      "session.list": () => ({ sessions: [runningSession] }),
      "session.send_turn": (params) => {
        sendCalls.push(params);
        return { turn_id: `t-${sendCalls.length}`, accepted_seq_id: sendCalls.length };
      },
    });

    // 空キュー時の cancelled/error では pausedQueueSessions を立てない
    store.onEnvelope(agent(1, { kind: "turn_finished", turn_id: "t0", stop_reason: "cancelled" }));
    expect(store.getState().pausedQueueSessions.s1).toBeUndefined();

    // 添付と reasoningEffort を保持してキュー投入し、直後に completed が届いても取りこぼさない（初回動的 import キャッチアップ）
    store.enqueuePrompt("s1", {
      id: "q1",
      prompt: "後続プロンプト",
      attachments: [{ source: "staged", attachment_id: "att-1" }],
      reasoningEffort: "high",
      createdAtMs: 100,
    });
    store.onEnvelope(agent(2, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }));
    // 直後に session_updated(idle) が重複して届いても排他ロックで二重送信しない
    store.onEnvelope(envelope(3, { type: "session_updated", session: { ...session, status: "idle" } }));

    await vi.waitFor(() => expect(sendCalls).toHaveLength(1));
    expect(sendCalls[0]).toEqual({
      session_id: "s1",
      prompt: "後続プロンプト",
      attachments: [{ source: "staged", attachment_id: "att-1" }],
      reasoning_effort: "high",
    });
    await vi.waitFor(() => expect(store.getState().queuedPrompts.s1).toBeUndefined());
  });

  it("TurnFinished(cancelled)直後のSessionUpdated(idle)では一時停止を維持し、手動再開または空キューからの再投入で解除する", async () => {
    const sendCalls: unknown[] = [];
    const runningSession = { ...session, status: "running" as const };
    const { store } = await liveStore(0, {
      "session.list": () => ({ sessions: [runningSession] }),
      "session.send_turn": (params) => {
        sendCalls.push(params);
        return { turn_id: `t-${sendCalls.length}`, accepted_seq_id: sendCalls.length };
      },
    });

    store.enqueuePrompt("s1", { id: "q1", prompt: "保持される指示", createdAtMs: 100 });
    store.onEnvelope(agent(1, { kind: "turn_finished", turn_id: "t1", stop_reason: "cancelled" }));
    expect(store.getState().pausedQueueSessions.s1).toBe(true);

    // 直後の SessionUpdated(idle) でも自動送信されない
    store.onEnvelope(envelope(2, { type: "session_updated", session: { ...session, status: "idle" } }));
    await new Promise((r) => setTimeout(r, 30));
    expect(sendCalls).toEqual([]);
    expect(store.getState().queuedPrompts.s1?.map((q) => q.id)).toEqual(["q1"]);

    // 手動再開で先頭が送信され、キューが空になると paused もクリアされる
    await (await store.getQueueRunner()).resumeSession("s1");
    expect(sendCalls).toEqual([{ session_id: "s1", prompt: "保持される指示" }]);
    expect(store.getState().queuedPrompts.s1).toBeUndefined();
    expect(store.getState().pausedQueueSessions.s1).toBeUndefined();
  });

  it("conflict時は先頭保持のまま指数バックオフで再試行し、非conflictエラー時はpaused+queueErrorsへ遷移する", async () => {
    let attempt = 0;
    const sendCalls: unknown[] = [];
    const runningSession = { ...session, status: "running" as const };
    const { store } = await liveStore(0, {
      "session.list": () => ({ sessions: [runningSession] }),
      "session.send_turn": (params) => {
        attempt += 1;
        sendCalls.push(params);
        if (attempt === 1) {
          return Promise.reject(new DaemonRpcError({ code: "conflict", message: "still busy" }));
        }
        if (attempt === 2) {
          return Promise.resolve({ turn_id: "t2", accepted_seq_id: 2 });
        }
        return Promise.reject(new Error("fatal backend error"));
      },
    });

    store.enqueuePrompt("s1", { id: "q1", prompt: "再試行テスト", createdAtMs: 100 });
    store.enqueuePrompt("s1", { id: "q2", prompt: "エラーテスト", createdAtMs: 200 });
    await store.getQueueRunner();

    vi.useFakeTimers();
    try {
      store.onEnvelope(agent(1, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }));
      store.onEnvelope(envelope(2, { type: "session_updated", session: { ...session, status: "idle" } }));

      // 初回送信は conflict で失敗し、先頭項目は残る
      await vi.advanceTimersByTimeAsync(0);
      expect(sendCalls).toHaveLength(1);
      expect(store.getState().queuedPrompts.s1?.map((q) => q.id)).toEqual(["q1", "q2"]);
      expect(store.getState().pausedQueueSessions.s1).toBeUndefined();

      // 250ms 後の再試行で q1 が成功・削除される
      await vi.advanceTimersByTimeAsync(250);
      expect(sendCalls).toHaveLength(2);
      expect(store.getState().queuedPrompts.s1?.map((q) => q.id)).toEqual(["q2"]);

      // 次ターン完了で q2 を送信し、非 conflict エラーで paused + queueErrors が設定される
      store.onEnvelope(agent(3, { kind: "turn_finished", turn_id: "t2", stop_reason: "completed" }));
      await vi.advanceTimersByTimeAsync(0);
      expect(sendCalls).toHaveLength(3);
      expect(store.getState().queuedPrompts.s1?.map((q) => q.id)).toEqual(["q2"]);
      expect(store.getState().pausedQueueSessions.s1).toBe(true);
      expect(store.getState().queueErrors.s1).toContain("fatal backend error");
    } finally {
      vi.useRealTimers();
    }
  });

  it("既に idle のセッションへ初回キュー追加された場合、新たなイベント無しでも自動送出される", async () => {
    const sendCalls: unknown[] = [];
    const { store } = await liveStore(0, {
      "session.list": () => ({ sessions: [session] }),
      "session.send_turn": (params) => {
        sendCalls.push(params);
        return { turn_id: "t1", accepted_seq_id: 1 };
      },
    });

    store.enqueuePrompt("s1", { id: "q-idle", prompt: "idle初回投入", createdAtMs: 100 });
    await vi.waitFor(() => expect(sendCalls).toEqual([{ session_id: "s1", prompt: "idle初回投入" }]));
    await vi.waitFor(() => expect(store.getState().queuedPrompts.s1).toBeUndefined());
  });

  it("sendTurn応答前にturn_finished(cancelled)が届いても後発のpausedQueueSessionsを上書き解除せず直後のidleで次キューを送出しない", async () => {
    const firstSend = deferred<{ turn_id: string; accepted_seq_id: number }>();
    const sendCalls: unknown[] = [];
    const runningSession = { ...session, status: "running" as const };
    const { store } = await liveStore(0, {
      "session.list": () => ({ sessions: [runningSession] }),
      "session.send_turn": (params) => {
        sendCalls.push(params);
        if (sendCalls.length === 1) return firstSend.promise;
        return Promise.resolve({ turn_id: "t-unexpected", accepted_seq_id: 99 });
      },
    });

    store.enqueuePrompt("s1", { id: "q1", prompt: "一件目", createdAtMs: 100 });
    store.enqueuePrompt("s1", { id: "q2", prompt: "二件目", createdAtMs: 200 });
    await store.getQueueRunner();

    store.onEnvelope(agent(1, { kind: "turn_finished", turn_id: "t0", stop_reason: "completed" }));
    await vi.waitFor(() => expect(sendCalls).toHaveLength(1));

    // sendTurn RPC 応答より先に後発キャンセルが届いて pausedQueueSessions が true になる
    store.onEnvelope(agent(2, { kind: "turn_finished", turn_id: "t1", stop_reason: "cancelled" }));
    expect(store.getState().pausedQueueSessions.s1).toBe(true);

    // その後 sendTurn RPC 応答が返っても pausedQueueSessions を解除しない
    firstSend.resolve({ turn_id: "t1", accepted_seq_id: 1 });
    await vi.waitFor(() => expect(store.getState().queuedPrompts.s1?.map((q) => q.id)).toEqual(["q2"]));
    expect(store.getState().pausedQueueSessions.s1).toBe(true);

    // 直後の SessionUpdated(idle) でも二件目は自動送出されない
    store.onEnvelope(envelope(3, { type: "session_updated", session: { ...session, status: "idle" } }));
    await new Promise((r) => setTimeout(r, 30));
    expect(sendCalls).toHaveLength(1);
    expect(store.getState().queuedPrompts.s1?.map((q) => q.id)).toEqual(["q2"]);
  });

  it("ライブイベント購読者へは受信時点で新しい封筒だけを渡し、リプレイ・重複・ハイドレーション補完は渡さない", async () => {
    const { store } = await liveStore();
    const listener = vi.fn();
    const unsubscribe = store.subscribeLiveEvents(listener);

    const live = { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } as const;
    store.onEnvelope(agent(1, live));
    store.onEnvelope(agent(1, live));
    expect(listener).toHaveBeenCalledTimes(1);
    expect(listener).toHaveBeenCalledWith({ type: "agent_event", session_id: "s1", event: live }, 1);

    store.onDisconnected();
    store.onEnvelope(connected(3));
    store.onEnvelope(agent(2, live));
    store.onEnvelope(envelope(3, { type: "replay_completed", replayed_count: 1, up_to_seq_id: 3 }));
    expect(listener).toHaveBeenCalledTimes(1);

    unsubscribe();
    store.onEnvelope(agent(4, live));
    expect(listener).toHaveBeenCalledTimes(1);
  });

  it("サイドバーのグループ単位を localStorage に保存し、次のストアへ引き継ぐ", async () => {
    const { store } = await liveStore();
    expect(store.getState().sidebarGroupMode).toBe("workspace");
    store.setSidebarGroupMode("project");
    expect(store.getState().sidebarGroupMode).toBe("project");
    expect(new CoreStore(fakeRpc().rpc).getState().sidebarGroupMode).toBe("project");
    store.setSidebarGroupMode("workspace");
  });

  it("localStorage へのアクセスが SecurityError でもグループ単位を workspace で始め、切替を反映する", async () => {
    const denied = vi.spyOn(window, "localStorage", "get").mockImplementation(() => {
      throw new DOMException("denied", "SecurityError");
    });
    try {
      expect(() => localStorage.getItem("probe")).toThrow("denied");
      const { store } = await liveStore();
      expect(store.getState().sidebarGroupMode).toBe("workspace");
      store.setSidebarGroupMode("project");
      expect(store.getState().sidebarGroupMode).toBe("project");
    } finally {
      denied.mockRestore();
    }
  });

  it("並べ替え結果に無い新規プロジェクトを残し、削除時は対象プロジェクトのセッションだけ解除する", async () => {
    const other: SessionSummary = { ...session, session_id: "s3", title: "Session 3", project_id: "p2" };
    const reordered = deferred<{ projects: ProjectRecord[] }>();
    const { store } = await liveStore(0, {
      "session.list": () => ({ sessions: [session, s2, other] }),
      "project.list": () => ({ projects: [project("p1", 0), project("p2", 1)] }),
      "project.create": () => project("p3", 2),
      "project.reorder": () => reordered.promise,
      "project.delete": () => ({ deleted: true, unassigned_session_ids: ["s2", "s3"] }),
    });
    const reordering = store.reorderProjects(["p2", "p1"]);
    await store.createProject({ name: "New" });
    reordered.resolve({ projects: [project("p2", 0), project("p1", 1)] });
    await reordering;
    expect(store.getState().projects.map((p) => p.project_id)).toEqual(["p2", "p1", "p3"]);

    await store.deleteProject("p1");
    expect(store.getState().sessions.s2.project_id).toBeUndefined();
    expect(store.getState().sessions.s3.project_id).toBe("p2");
  });

  it("createSession で未登録の Scratch ワークスペースが自動作成された場合、workspace.list を同期し権限モード更新と worktree 省略が機能する", async () => {
    const scratchWorkspace: WorkspaceRecord = {
      workspace_id: "ws_scratch",
      name: "Scratch",
      root_path: "/tmp/nexum-scratch",
      is_git_repo: false,
      is_scratch: true,
      sort_order: 1,
      is_collapsed: false,
      created_at_ms: 10,
      updated_at_ms: 10,
    };
    const scratchSession: SessionSummary = {
      ...session,
      session_id: "s_scratch",
      workspace_id: "ws_scratch",
      title: "Quick note",
      permission_mode: "approval_required",
    };
    let workspaceListCalls = 0;
    const { store, calls } = await liveStore(0, {
      "workspace.list": () => {
        workspaceListCalls++;
        return { workspaces: workspaceListCalls === 1 ? [workspace] : [workspace, scratchWorkspace] };
      },
      "session.create": () => scratchSession,
      "session.update": (params) => ({
        ...scratchSession,
        permission_mode: (params as { permission_mode?: SessionSummary["permission_mode"] }).permission_mode,
      }),
      "workflow.list": () => ({ runs: [] }),
    });

    const created = await store.createSession({ driver_id: "mock", title: "Quick note" });
    expect(created.session_id).toBe("s_scratch");
    expect(workspaceListCalls).toBe(2);
    expect(store.getState().workspaces.ws_scratch).toEqual(scratchWorkspace);
    expect(store.getState().workspaceOrder).toEqual(["w1", "ws_scratch"]);
    expect(store.getState().sessions.s_scratch).toEqual(scratchSession);

    const worktreeCallsBefore = calls.filter((c) => c.method === "worktree.list").length;
    store.setActiveWorkspace("ws_scratch");
    await flush();
    expect(store.getState().activeWorkspaceId).toBe("ws_scratch");
    expect(calls.filter((c) => c.method === "worktree.list").length).toBe(worktreeCallsBefore);

    const updated = await store.updateSession({
      session_id: "s_scratch",
      update_project: false,
      update_model: false,
      update_reasoning_effort: false,
      update_permission_mode: true,
      permission_mode: "auto_edit",
    });
    expect(updated.permission_mode).toBe("auto_edit");
    expect(store.getState().sessions.s_scratch.permission_mode).toBe("auto_edit");
  });

  it("createSession 後の workspace.list が一時失敗しても Scratch 暫定レコードを補い setActiveWorkspace と updateSession を維持する", async () => {
    const scratchSession: SessionSummary = {
      ...session,
      session_id: "s_scratch_fallback",
      workspace_id: "ws_scratch",
      title: "Fallback note",
    };
    let workspaceListCalls = 0;
    const { store } = await liveStore(0, {
      "workspace.list": () => {
        workspaceListCalls++;
        if (workspaceListCalls > 1) throw new Error("temporary failure");
        return { workspaces: [workspace] };
      },
      "session.create": () => scratchSession,
      "session.update": (params) => ({
        ...scratchSession,
        permission_mode: (params as { permission_mode?: SessionSummary["permission_mode"] }).permission_mode,
      }),
      "workflow.list": () => ({ runs: [] }),
    });

    const created = await store.createSession({ driver_id: "mock", title: "Fallback note" });
    expect(created).toEqual(scratchSession);
    expect(store.getState().sessions.s_scratch_fallback).toEqual(scratchSession);
    expect(store.getState().workspaces.ws_scratch?.is_scratch).toBe(true);

    store.setActiveWorkspace("ws_scratch");
    expect(store.getState().activeWorkspaceId).toBe("ws_scratch");

    await store.updateSession({
      session_id: "s_scratch_fallback",
      update_project: false,
      update_model: false,
      update_reasoning_effort: false,
      update_permission_mode: true,
      permission_mode: "plan",
    });
    expect(store.getState().sessions.s_scratch_fallback.permission_mode).toBe("plan");
  });

  it("既登録ワークスペースへの createSession は追加の workspace.list を発行しない", async () => {
    const nextSession: SessionSummary = { ...session, session_id: "s_existing_ws", title: "Existing WS" };
    let workspaceListCalls = 0;
    const { store } = await liveStore(0, {
      "workspace.list": () => {
        workspaceListCalls++;
        return { workspaces: [workspace] };
      },
      "session.create": () => nextSession,
    });

    await store.createSession({ workspace_id: "w1", driver_id: "mock", title: "Existing WS" });
    expect(workspaceListCalls).toBe(1);
    expect(store.getState().sessions.s_existing_ws).toEqual(nextSession);
  });

  it("createSession の workspace.list 待機中に切断された場合は旧世代の孤立セッションをストアへ書き込まない", async () => {
    const scratchSession: SessionSummary = {
      ...session,
      session_id: "s_stale_gen",
      workspace_id: "ws_scratch",
      title: "Stale generation",
    };
    let resolveList: ((value: { workspaces: WorkspaceRecord[] }) => void) | undefined;
    let workspaceListCalls = 0;
    const { store } = await liveStore(0, {
      "workspace.list": () => {
        workspaceListCalls++;
        if (workspaceListCalls === 1) return { workspaces: [workspace] };
        return new Promise<{ workspaces: WorkspaceRecord[] }>((resolve) => {
          resolveList = resolve;
        });
      },
      "session.create": () => scratchSession,
    });

    const pending = store.createSession({ driver_id: "mock", title: "Stale generation" });
    await flush();
    store.onDisconnected();
    resolveList?.({
      workspaces: [
        workspace,
        {
          workspace_id: "ws_scratch",
          name: "Scratch",
          root_path: "/tmp/nexum-scratch",
          is_git_repo: false,
          is_scratch: true,
          sort_order: 1,
          is_collapsed: false,
          created_at_ms: 10,
          updated_at_ms: 10,
        },
      ],
    });
    const returned = await pending;
    expect(returned.session_id).toBe("s_stale_gen");
    expect(store.getState().sessions.s_stale_gen).toBeUndefined();
    expect(store.getState().workspaces.ws_scratch).toBeUndefined();
  });

  it("createSession の workspace.list 同期は新規ワークスペースのみ upsert し既存ワークスペースの削除・レイアウト更新を巻き戻さない", async () => {
    const deletedWorkspace: WorkspaceRecord = {
      ...workspace,
      workspace_id: "w_deleted",
      name: "Deleted",
      root_path: "/work/deleted",
      sort_order: 1,
    };
    const scratchWorkspace: WorkspaceRecord = {
      workspace_id: "ws_scratch",
      name: "Scratch",
      root_path: "/tmp/nexum-scratch",
      is_git_repo: false,
      is_scratch: true,
      sort_order: 2,
      is_collapsed: false,
      created_at_ms: 10,
      updated_at_ms: 10,
    };
    const scratchSession: SessionSummary = {
      ...session,
      session_id: "s_scratch_safe",
      workspace_id: "ws_scratch",
      title: "Safe upsert",
    };
    let resolveList: ((value: { workspaces: WorkspaceRecord[] }) => void) | undefined;
    let workspaceListCalls = 0;
    const { store } = await liveStore(0, {
      "workspace.list": () => {
        workspaceListCalls++;
        if (workspaceListCalls === 1) return { workspaces: [workspace, deletedWorkspace] };
        return new Promise<{ workspaces: WorkspaceRecord[] }>((resolve) => {
          resolveList = resolve;
        });
      },
      "workspace.update_layout": () => ({ updated: true }),
      "session.create": () => scratchSession,
    });

    const pending = store.createSession({ driver_id: "mock", title: "Safe upsert" });
    await flush();
    // 待機中に別ワークスペース削除と楽観的レイアウト更新が起きた状況を再現する。
    store.onEnvelope({ seq_id: 1, timestamp_ms: 20, event: { type: "workspace_deleted", workspace_id: "w_deleted" } });
    await store.saveLayout("w1", '{"optimistic":true}');
    resolveList?.({
      workspaces: [{ ...workspace, dock_layout_json: '{"stale":true}' }, deletedWorkspace, scratchWorkspace],
    });
    await pending;

    expect(store.getState().workspaces.w_deleted).toBeUndefined();
    expect(store.getState().workspaces.w1.dock_layout_json).toBe('{"optimistic":true}');
    expect(store.getState().workspaces.ws_scratch).toEqual(scratchWorkspace);
    expect(store.getState().workspaceOrder).toEqual(["w1", "ws_scratch"]);
  });

  it("createPty は session_id を含めて RPC へ渡し state.ptys へ保持する", async () => {
    const { store, calls } = await liveStore(0, {
      "pty.create": (params) => {
        const p = params as { workspace_id: string; session_id?: string; working_dir?: string };
        return {
          pty_id: "pty_s1",
          workspace_id: p.workspace_id,
          session_id: p.session_id,
          working_dir: p.working_dir ?? "/work/repo",
          shell: "sh",
          cols: 80,
          rows: 24,
          alive: true,
          created_at_ms: 100,
        };
      },
    });

    const created = await store.createPty({ workspace_id: "w1", session_id: "s1", cols: 80, rows: 24 });
    expect(created.session_id).toBe("s1");
    expect(calls.find((c) => c.method === "pty.create")?.params).toMatchObject({
      workspace_id: "w1",
      session_id: "s1",
    });
    expect(store.getState().ptys.pty_s1.info.session_id).toBe("s1");
  });
});

describe("CoreStore v1.6: PC グループ", () => {
  const peerWorkspace: WorkspaceRecord = { ...workspace, workspace_id: "peer::pc_b::w9", name: "remote-repo" };
  const peerSession = (id: string, peerId = "pc_b"): SessionSummary => ({
    ...session,
    session_id: `peer::${peerId}::${id}`,
    workspace_id: `peer::${peerId}::w9`,
    title: `Remote ${id}`,
  });
  const peerAttention = (id: string, peerId = "pc_b", sessionId = "s9"): AttentionItem => ({
    attention_id: `peer::${peerId}::${id}`,
    workspace_id: `peer::${peerId}::w9`,
    session_id: `peer::${peerId}::${sessionId}`,
    kind: "tool_approval",
    status: "pending",
    title: `Remote ${id}`,
    options: [],
    blocked_downstream_count: 0,
    created_at_ms: 5,
  });
  const member = (peerId: string, patch: Partial<PeerMemberSummary> = {}): PeerMemberSummary => ({
    peer_id: peerId,
    display_name: peerId.toUpperCase(),
    role: "member",
    is_self: false,
    status: "online",
    workspace_count: 1,
    session_count: 1,
    drivers: [],
    ...patch,
  });
  const localPeer = { peer_id: "pc_a", display_name: "PC_A", detected_lan_urls: [], lan_listener_active: false };
  const group = {
    group_id: "g1",
    name: "home",
    role: "owner" as const,
    coordinator_url: "https://example.invalid",
    candidate_urls: [] as string[],
    lan_enabled: false,
    created_at_ms: 1,
    updated_at_ms: 1,
  };
  const status = (patch: Partial<PeerGroupStatusResult> = {}): PeerGroupStatusResult => ({
    local_peer: localPeer,
    group,
    members: [member("pc_a", { is_self: true }), member("pc_b"), member("pc_c")],
    peer_workspaces: [{ peer_id: "pc_b", peer_name: "PC_B", workspace: peerWorkspace }],
    peer_sessions: [{ peer_id: "pc_b", peer_name: "PC_B", session: peerSession("s9") }],
    peer_attentions: [{ peer_id: "pc_b", peer_name: "PC_B", item: peerAttention("a9") }],
    ...patch,
  });
  const peerStore = (overrides: Handlers = {}) => liveStore(0, { "peer_group.status": () => status(), ...overrides });
  const expectSynced = (store: CoreStore) => {
    const state = store.getState();
    expect(state.peerGroup?.peer_workspaces).toEqual(Object.values(state.peerWorkspaces));
    expect(state.peerGroup?.peer_sessions).toEqual(Object.values(state.peerSessions));
    expect(state.peerGroup?.peer_attentions).toEqual(Object.values(state.peerAttentions));
  };

  it("ピアスコープ ID を Rust 側と同じ規則で生成・厳格に分解する", () => {
    expect(formatPeerScopedId("pc_01", "sess-123")).toBe("peer::pc_01::sess-123");
    expect(parsePeerScopedId("peer::pc_01::sess-123")).toEqual({ peerId: "pc_01", rawId: "sess-123" });
    expect(parsePeerScopedId("peer::pc_01::ns::item")).toEqual({ peerId: "pc_01", rawId: "ns::item" });
    expect(parsePeerScopedId(formatPeerScopedId("pc-2", PEER_SCRATCH_WORKSPACE_SENTINEL))).toEqual({
      peerId: "pc-2",
      rawId: PEER_SCRATCH_WORKSPACE_SENTINEL,
    });
    for (const invalid of [
      "sess-123",
      "peer::pc_01",
      "peer::::sess-123",
      "peer::pc_01::",
      "peer::pc/01::sess-1",
      "peer::pc 01::sess-1",
      `peer::${"x".repeat(65)}::sess-1`,
      "peer::pc_a::peer::pc_b::sess-1",
      "peer::pc_a:: peer::pc_b::sess-1",
      "peer::pc_a::sess-1\r\n",
      "peer::pc_a::\0",
      "peer::pc_a::sess 1",
    ]) {
      expect(parsePeerScopedId(invalid)).toBeNull();
    }
    expect(isPeerScopedId("peer::pc_b::s1")).toBe(true);
    expect(isPeerScopedId("s1")).toBe(false);
    expect(isPeerScopedId(null)).toBe(false);
    expect(isPeerScopedId(undefined)).toBe(false);
  });

  it("ハイドレーションで peer_group.status を取り込み、未対応デーモンでは peerGroup を null のまま同期する", async () => {
    const { store } = await peerStore();
    const state = store.getState();
    expect(state.peerGroup?.group?.group_id).toBe("g1");
    expect(Object.keys(state.peerWorkspaces)).toEqual(["peer::pc_b::w9"]);
    expect(Object.keys(state.peerSessions)).toEqual(["peer::pc_b::s9"]);
    expect(Object.keys(state.peerAttentions)).toEqual(["peer::pc_b::a9"]);
    expect(Object.keys(state.peerDriversByPeer).sort()).toEqual(["pc_b", "pc_c"]);
    expectSynced(store);

    const legacy = await liveStore();
    expect(legacy.store.getState()).toMatchObject({
      hydrated: true,
      peerGroup: null,
      peerWorkspaces: {},
      peerSessions: {},
      peerAttentions: {},
      peerDriversByPeer: {},
    });
  });

  it("ローカルとピアの要対応を合わせて並べ、未処理数とセッション・ワークスペース・実行元 PC を引ける", async () => {
    const local: AttentionItem = { ...peerAttention("x"), attention_id: "a1", workspace_id: "w1", session_id: "s1", created_at_ms: 9 };
    const { store } = await peerStore({ "attention.list": () => ({ items: [local] }) });
    const state = store.getState();
    expect(selectSortedAttentionItems(state).map((item) => item.attention_id)).toEqual(["peer::pc_b::a9", "a1"]);
    expect(selectSortedAttentionItems(state)).toBe(selectSortedAttentionItems(store.getState()));
    expect(selectPendingAttentionCount(state)).toBe(2);
    expect(selectAnySession(state, "s1")?.title).toBe("Session 1");
    expect(selectAnySession(state, "peer::pc_b::s9")?.title).toBe("Remote s9");
    expect(selectAnyWorkspace(state, "peer::pc_b::w9")?.name).toBe("remote-repo");
    expect(selectSessionPeer(state, "peer::pc_b::s9")).toEqual({ peerId: "pc_b", peerName: "PC_B" });
    expect(selectSessionPeer(state, "s1")).toBeNull();
  });

  it("peer_snapshot_synced は該当 PC の記録だけを差し替え、消えたセッションの会話を取り除く", async () => {
    const { store } = await peerStore();
    await store.ensureSessionEvents("peer::pc_b::s9");
    expect(store.getState().sessionTurns["peer::pc_b::s9"]?.loaded).toBe(true);
    store.onEnvelope(
      envelope(1, {
        type: "peer_snapshot_synced",
        peer_id: "pc_c",
        peer_name: "PC_C",
        workspaces: [],
        sessions: [{ peer_id: "pc_c", peer_name: "PC_C", session: peerSession("s1", "pc_c") }],
        drivers: [{ driver_id: "mock" } as never],
        attentions: [],
      }),
    );
    store.onEnvelope(
      envelope(2, {
        type: "peer_snapshot_synced",
        peer_id: "pc_b",
        peer_name: "PC_B",
        workspaces: [],
        sessions: [{ peer_id: "pc_b", peer_name: "PC_B", session: peerSession("s10") }],
        drivers: [],
        attentions: [],
      }),
    );
    const state = store.getState();
    expect(Object.keys(state.peerSessions).sort()).toEqual(["peer::pc_b::s10", "peer::pc_c::s1"]);
    expect(state.peerWorkspaces).toEqual({});
    expect(state.peerAttentions).toEqual({});
    expect(state.peerDriversByPeer.pc_c).toHaveLength(1);
    expect(state.sessionTurns["peer::pc_b::s9"]).toBeUndefined();
    expectSynced(store);
  });

  it("worktree.list の古い応答が新しい一覧を上書きせず、消えたピアワークスペースの一覧と取得中の応答を破棄する", async () => {
    type Listed = { worktrees: { path: string; branch: string; is_main: boolean; is_bare: boolean; is_detached: boolean }[] };
    const wt = (path: string) => ({ worktrees: [{ path, branch: "main", is_main: true, is_bare: false, is_detached: false }] });
    const pending: ReturnType<typeof deferred<Listed>>[] = [];
    const { store } = await peerStore({
      "worktree.list": () => {
        const next = deferred<Listed>();
        pending.push(next);
        return next.promise;
      },
    });
    const id = "peer::pc_b::w9";
    pending.length = 0;

    const older = store.refreshWorktrees(id);
    const newer = store.refreshWorktrees(id);
    pending[1].resolve(wt("/new"));
    await newer;
    pending[0].resolve(wt("/old"));
    await older;
    expect(store.getState().worktreesByWorkspace[id]?.map((w) => w.path)).toEqual(["/new"]);

    const inFlight = store.refreshWorktrees(id);
    store.onEnvelope(
      envelope(1, { type: "peer_snapshot_synced", peer_id: "pc_b", peer_name: "PC_B", workspaces: [], sessions: [], drivers: [], attentions: [] }),
    );
    expect(store.getState().worktreesByWorkspace[id]).toBeUndefined();
    pending[2].resolve(wt("/stale"));
    await inFlight;
    expect(store.getState().worktreesByWorkspace[id]).toBeUndefined();
  });

  it("peer_session_updated / peer_attention_updated / peer_session_deleted を反映し peerGroup の一覧も揃える", async () => {
    const { store } = await peerStore();
    store.onEnvelope(
      envelope(1, { type: "peer_session_updated", peer_id: "pc_b", peer_name: "PC_B", session: { ...peerSession("s9"), title: "Renamed" } }),
    );
    store.onEnvelope(
      envelope(2, { type: "peer_attention_updated", peer_id: "pc_b", peer_name: "PC_B", item: { ...peerAttention("a9"), status: "resolved" } }),
    );
    expect(store.getState().peerSessions["peer::pc_b::s9"].session.title).toBe("Renamed");
    expect(selectPendingAttentionCount(store.getState())).toBe(0);
    expectSynced(store);

    await store.ensureSessionEvents("peer::pc_b::s9");
    store.onEnvelope(envelope(3, { type: "peer_session_deleted", peer_id: "pc_b", session_id: "peer::pc_b::s9" }));
    expect(store.getState().peerSessions).toEqual({});
    expect(store.getState().sessionTurns["peer::pc_b::s9"]).toBeUndefined();
    expectSynced(store);
  });

  it("peer_agent_event をローカルと同じ会話パイプラインへ流し、取得中のイベントも取りこぼさない", async () => {
    const page = deferred<{ events: PersistedSessionEvent[]; has_more: boolean }>();
    const id = "peer::pc_b::s9";
    const { store } = await peerStore({
      "session.events": (params) =>
        (params as SessionEventsParams).session_id === id ? page.promise : { events: [], has_more: false },
    });
    const loading = store.ensureSessionEvents(id);
    const peerAgent = (seqId: number, event: NormalizedAgentEvent) =>
      envelope(seqId, { type: "peer_agent_event", peer_id: "pc_b", session_id: id, event });
    store.onEnvelope(peerAgent(1, { kind: "turn_started", turn_id: "t1" }));
    page.resolve({ events: [], has_more: false });
    await loading;
    store.onEnvelope(peerAgent(2, { kind: "text_delta", turn_id: "t1", delta: "remote" }));
    const turn = store.getState().sessionTurns[id].turns.t1;
    expect(turn.parts.map((part) => (part.kind === "text" ? part.text : "")).join("")).toBe("remote");
  });

  it("peer_group_changed で失効・離脱したメンバーの記録を取り除き、グループ離脱で全ピア状態を空にする", async () => {
    const { store } = await peerStore();
    const changed = (seqId: number, members: PeerMemberSummary[], withGroup = true) =>
      envelope(seqId, {
        type: "peer_group_changed",
        local_peer: localPeer,
        ...(withGroup ? { group } : {}),
        members,
      });
    store.onEnvelope(changed(1, [member("pc_a", { is_self: true }), member("pc_b", { status: "offline" }), member("pc_c")]));
    expect(Object.keys(store.getState().peerSessions)).toEqual(["peer::pc_b::s9"]);
    expect(store.getState().peerGroup?.members.find((m) => m.peer_id === "pc_b")?.status).toBe("offline");

    store.onEnvelope(changed(2, [member("pc_a", { is_self: true }), member("pc_b", { status: "revoked" }), member("pc_c")]));
    expect(store.getState().peerSessions).toEqual({});
    expect(store.getState().peerWorkspaces).toEqual({});
    expect(store.getState().peerAttentions).toEqual({});
    expect(Object.keys(store.getState().peerDriversByPeer)).toEqual(["pc_c"]);
    expectSynced(store);

    store.onEnvelope(changed(3, [member("pc_a", { is_self: true })], false));
    expect(store.getState().peerGroup?.group).toBeUndefined();
    expect(store.getState().peerDriversByPeer).toEqual({});
  });

  it("ピアスコープ ID のセッション・要対応操作はピア記録を更新し、ローカルの workspace.list を呼ばない", async () => {
    const created = peerSession("s20");
    const { store, calls } = await peerStore({
      "session.create": () => created,
      "session.update": () => ({ ...created, title: "Updated" }),
      "session.set_completed": () => ({ session: { ...created, title: "Done" } }),
      "session.delete": () => ({}),
      "attention.resolve": () => ({ item: { ...peerAttention("a9"), status: "resolved" } }),
      "attention.dismiss": () => ({ item: { ...peerAttention("a9"), status: "dismissed" } }),
    });
    calls.length = 0;
    await store.createSession({ workspace_id: "peer::pc_b::w9", driver_id: "mock" } as never);
    expect(calls.map((c) => c.method)).toEqual(["session.create"]);
    expect(store.getState().peerSessions["peer::pc_b::s20"]).toMatchObject({ peer_id: "pc_b", peer_name: "PC_B" });
    expect(store.getState().sessions["peer::pc_b::s20"]).toBeUndefined();

    await store.updateSession({ session_id: created.session_id } as never);
    expect(store.getState().peerSessions[created.session_id].session.title).toBe("Updated");
    await store.setSessionCompleted(created.session_id, true);
    expect(store.getState().peerSessions[created.session_id].session.title).toBe("Done");
    await store.resolveAttention("peer::pc_b::a9", { kind: "approve" });
    expect(store.getState().peerAttentions["peer::pc_b::a9"].item.status).toBe("resolved");
    await store.dismissAttention("peer::pc_b::a9");
    expect(store.getState().peerAttentions["peer::pc_b::a9"].item.status).toBe("dismissed");
    expect(store.getState().attentionItems["peer::pc_b::a9"]).toBeUndefined();

    await store.deleteSession(created.session_id);
    expect(store.getState().peerSessions[created.session_id]).toBeUndefined();
    expectSynced(store);
  });

  it("PC グループ操作の結果で状態を更新し、退出時は自端末以外のピア状態を空にする", async () => {
    const { store, calls } = await peerStore({
      "peer_group.create": () => status({ peer_sessions: [] }),
      "peer_group.revoke_member": () => status({ members: [member("pc_a", { is_self: true }), member("pc_b")] }),
      "peer_group.create_invite": () => ({ invite_code: "code", invite_uri: "uri", join_url: "url", candidate_urls: [], expires_at_ms: 1, qr_svg: "" }),
      "peer_group.leave": () => ({ left: true }),
    });
    await store.createPeerGroup({ name: "home" });
    expect(store.getState().peerSessions).toEqual({});
    await store.revokePeerGroupMember("pc_c");
    expect(calls.find((c) => c.method === "peer_group.revoke_member")?.params).toEqual({ peer_id: "pc_c" });
    expect(Object.keys(store.getState().peerDriversByPeer)).toEqual(["pc_b"]);
    expect((await store.createPeerGroupInvite({ ttl_secs: 60 })).invite_code).toBe("code");
    await store.leavePeerGroup();
    expect(store.getState().peerGroup).toMatchObject({ members: [{ peer_id: "pc_a" }] });
    expect(store.getState().peerGroup?.group).toBeUndefined();
    expect(store.getState().peerWorkspaces).toEqual({});
    expect(store.getState().peerAttentions).toEqual({});
  });

  it("ピア会話は永続 seq_id の後に届く小さい自端末の封筒 seq_id の peer_agent_event も適用する", async () => {
    const id = "peer::pc_b::s9";
    const { store, calls } = await peerStore({
      "session.events": (params) => {
        const { session_id, after_seq_id } = params as SessionEventsParams;
        if (session_id !== id) return { events: [], has_more: false };
        return after_seq_id
          ? { events: [], has_more: false }
          : { events: [{ ...persisted(10000, { kind: "turn_started", turn_id: "t1" }), session_id: id }], has_more: true };
      },
    });
    await store.ensureSessionEvents(id);
    expect(calls.filter((c) => c.method === "session.events").map((c) => c.params)).toContainEqual(
      expect.objectContaining({ session_id: id, after_seq_id: 10000 }),
    );
    store.onEnvelope(
      envelope(12, { type: "peer_agent_event", peer_id: "pc_b", session_id: id, event: { kind: "text_delta", turn_id: "t1", delta: "live" } }),
    );
    const turn = store.getState().sessionTurns[id].turns.t1;
    expect(turn.parts.map((part) => (part.kind === "text" ? part.text : "")).join("")).toBe("live");
  });

  it("ピア会話は oldestSeqId を保持したまま lastSeqId のみ 0 に戻し、過去チャンク取得とライブ封筒を両立する", async () => {
    const id = "peer::pc_b::s9";
    const { store, calls } = await peerStore({
      "session.events": (params) => {
        const { session_id, before_seq_id } = params as SessionEventsParams;
        if (session_id !== id) return { events: [], has_more: false };
        if (before_seq_id === 10000) {
          return {
            events: [{ ...persisted(9000, { kind: "text_delta", turn_id: "t0", delta: "older" }), session_id: id }],
            has_more: false,
            oldest_seq_id: 9000,
            older_item_count: 0,
          };
        }
        return {
          events: [{ ...persisted(10000, { kind: "turn_started", turn_id: "t1" }), session_id: id }],
          has_more: false,
          oldest_seq_id: 10000,
          older_item_count: 1,
        };
      },
    });
    await store.ensureSessionEvents(id);
    expect(store.getState().sessionTurns[id]).toMatchObject({
      lastSeqId: 0,
      oldestSeqId: 10000,
      olderItemCount: 1,
    });
    store.onEnvelope(
      envelope(12, { type: "peer_agent_event", peer_id: "pc_b", session_id: id, event: { kind: "text_delta", turn_id: "t1", delta: "live" } }),
    );
    await store.loadOlderSessionEvents(id);
    expect(calls.filter((c) => c.method === "session.events").map((c) => c.params)).toContainEqual({
      session_id: id,
      before_seq_id: 10000,
      tail_items: 24,
      limit: 2000,
    });
    const timeline = store.getState().sessionTurns[id];
    expect(timeline.lastSeqId).toBe(12);
    expect(timeline.olderItemCount).toBe(0);
    expect(timeline.items).toEqual([
      { type: "turn", turnId: "t0" },
      { type: "turn", turnId: "t1" },
    ]);
    expect(timeline.turns.t1.parts.map((part) => (part.kind === "text" ? part.text : "")).join("")).toBe("live");
  });

  it("失効・離脱・未知・自端末のピアの遅延イベントで記録を復活させない", async () => {
    const { store } = await peerStore({ "peer_group.leave": () => ({ left: true }) });
    store.onEnvelope(
      envelope(1, {
        type: "peer_group_changed",
        local_peer: localPeer,
        group,
        members: [member("pc_a", { is_self: true }), member("pc_b", { status: "revoked" }), member("pc_c")],
      }),
    );
    store.onEnvelope(envelope(2, { type: "peer_session_updated", peer_id: "pc_b", peer_name: "PC_B", session: peerSession("s9") }));
    store.onEnvelope(envelope(3, { type: "peer_attention_updated", peer_id: "pc_b", peer_name: "PC_B", item: peerAttention("a9") }));
    store.onEnvelope(envelope(4, { type: "peer_session_updated", peer_id: "pc_x", peer_name: "PC_X", session: peerSession("s1", "pc_x") }));
    store.onEnvelope(envelope(5, { type: "peer_session_updated", peer_id: "pc_a", peer_name: "PC_A", session: peerSession("s1", "pc_a") }));
    store.onEnvelope(
      envelope(6, {
        type: "peer_snapshot_synced",
        peer_id: "pc_b",
        peer_name: "PC_B",
        workspaces: [{ peer_id: "pc_b", peer_name: "PC_B", workspace: peerWorkspace }],
        sessions: [{ peer_id: "pc_b", peer_name: "PC_B", session: peerSession("s9") }],
        drivers: [],
        attentions: [],
      }),
    );
    // 送信元と ID のピアが食い違う記録も取り込まない。
    store.onEnvelope(envelope(7, { type: "peer_session_updated", peer_id: "pc_c", peer_name: "PC_C", session: peerSession("s2", "pc_b") }));
    store.onEnvelope(
      envelope(8, {
        type: "peer_snapshot_synced",
        peer_id: "pc_c",
        peer_name: "PC_C",
        workspaces: [],
        sessions: [{ peer_id: "pc_b", peer_name: "PC_B", session: peerSession("s3") }],
        drivers: [],
        attentions: [],
      }),
    );
    const state = store.getState();
    expect(state.peerSessions).toEqual({});
    expect(state.peerWorkspaces).toEqual({});
    expect(state.peerAttentions).toEqual({});
    expect(state.peerDriversByPeer.pc_b).toBeUndefined();

    await store.leavePeerGroup();
    store.onEnvelope(envelope(9, { type: "peer_session_updated", peer_id: "pc_c", peer_name: "PC_C", session: peerSession("s1", "pc_c") }));
    expect(store.getState().peerSessions).toEqual({});
  });

  it("退出・切断前に送った peer_group.status の遅延応答で新しい状態を上書きしない", async () => {
    let respond: () => unknown = () => status();
    const { store } = await peerStore({
      "peer_group.status": () => respond(),
      "peer_group.leave": () => ({ left: true }),
    });
    const pending = deferred<PeerGroupStatusResult>();
    respond = () => pending.promise;
    const refreshing = store.refreshPeerGroup();
    await store.leavePeerGroup();
    pending.resolve(status());
    expect((await refreshing).group?.group_id).toBe("g1");
    expect(store.getState().peerGroup?.group).toBeUndefined();
    expect(store.getState().peerSessions).toEqual({});

    respond = () => status();
    const { store: other } = await peerStore({ "peer_group.status": () => respond() });
    const late = deferred<PeerGroupStatusResult>();
    respond = () => late.promise;
    const stale = other.refreshPeerGroup();
    other.onDisconnected();
    late.resolve(status({ peer_sessions: [] }));
    await stale;
    expect(Object.keys(other.getState().peerSessions)).toEqual(["peer::pc_b::s9"]);
  });

  it("peer_session_deleted で該当セッションの要対応も取り除く", async () => {
    const { store } = await peerStore();
    store.onEnvelope(envelope(1, { type: "peer_session_deleted", peer_id: "pc_b", session_id: "peer::pc_b::s9" }));
    expect(store.getState().peerAttentions).toEqual({});
    expect(selectPendingAttentionCount(store.getState())).toBe(0);
    expectSynced(store);
  });

  it("別グループへの peer_group_changed では前グループの記録を持ち越さない", async () => {
    const { store } = await peerStore();
    store.onEnvelope(
      envelope(1, {
        type: "peer_group_changed",
        local_peer: localPeer,
        group: { ...group, group_id: "g2" },
        members: [member("pc_a", { is_self: true }), member("pc_b")],
      }),
    );
    expect(store.getState().peerSessions).toEqual({});
    expect(store.getState().peerWorkspaces).toEqual({});
    expect(store.getState().peerAttentions).toEqual({});
  });

  it("ピアの Scratch へ作成したセッションには暫定の Scratch ワークスペース記録を補う", async () => {
    const created: SessionSummary = {
      ...peerSession("s30"),
      workspace_id: "peer::pc_b::tmp1",
      target: { kind: "local", working_dir: "/remote/tmp/scratch-1" } as never,
    };
    const { store } = await peerStore({ "session.create": () => created });
    await store.createSession({
      workspace_id: formatPeerScopedId("pc_b", PEER_SCRATCH_WORKSPACE_SENTINEL),
      driver_id: "mock",
    } as never);
    const record = store.getState().peerWorkspaces["peer::pc_b::tmp1"];
    expect(record).toMatchObject({ peer_id: "pc_b", peer_name: "PC_B" });
    expect(record.workspace).toMatchObject({ is_scratch: true, is_git_repo: false, name: "Scratch", root_path: "" });
    expectSynced(store);
  });
});

describe("CoreStore v1.6: プロバイダー接続", () => {
  const conn = (id: string, overrides: Partial<ProviderConnectionView> = {}): ProviderConnectionView => ({
    provider_id: id,
    driver_id: id,
    kind: "plan_cli",
    auth_layer: "plan_cli",
    default_display_name: id,
    display_name: id,
    enabled: true,
    usable: true,
    installed: true,
    update_supported: false,
    usage_access_enabled: false,
    has_api_key: false,
    auth_status: { status: "authenticated" },
    available_models: [],
    checked_at_ms: 1,
    ...overrides,
  });

  it("list / refresh を取得し、後発の要求があれば古い応答で上書きしない", async () => {
    const slow = deferred<{ providers: ProviderConnectionView[]; checked_at_ms: number }>();
    const { store, calls } = await liveStore(1, {
      "provider.connections.list": () => slow.promise,
      "provider.connections.refresh": () => ({ providers: [conn("claude-cli")], checked_at_ms: 20 }),
    });
    expect(store.getState()).toMatchObject({ providerConnectionsLoaded: false, providerConnectionsCheckedAtMs: null });

    const first = store.loadProviderConnections();
    expect(store.getState().providerConnectionsLoading).toBe(true);
    await store.loadProviderConnections(true);
    slow.resolve({ providers: [conn("acp:codex")], checked_at_ms: 10 });
    await first;
    expect(store.getState()).toMatchObject({
      providerConnectionsLoaded: true,
      providerConnectionsLoading: false,
      providerConnectionsCheckedAtMs: 20,
    });
    expect(store.getState().providerConnections.map((p) => p.provider_id)).toEqual(["claude-cli"]);
    expect(calls.filter((c) => c.method === "provider.connections.refresh").map((c) => c.params)).toEqual([{}]);
  });

  it("update / test の結果を一覧へ反映し、provider_connections_changed で再同期する", async () => {
    let listed = [conn("claude-cli"), conn("acp:codex")];
    const { store, calls } = await liveStore(1, {
      "provider.connections.list": () => ({ providers: listed, checked_at_ms: 5 }),
      "provider.connections.update": () => conn("acp:codex", { enabled: false, usable: false }),
      "provider.connections.test": () => ({ provider: conn("claude-cli", { detected_version: "v2.0.0" }), ok: true, message: "ok" }),
    });
    await store.loadProviderConnections();
    await store.updateProviderConnection({ provider_id: "acp:codex", enabled: false });
    expect(store.getState().providerConnections.find((p) => p.provider_id === "acp:codex")?.enabled).toBe(false);
    const result = await store.testProviderConnection("claude-cli");
    expect(result.ok).toBe(true);
    expect(store.getState().providerConnections.find((p) => p.provider_id === "claude-cli")?.detected_version).toBe("v2.0.0");

    listed = [conn("claude-cli", { usable: false })];
    store.onEnvelope(envelope(2, { type: "provider_connections_changed", checked_at_ms: 30 }));
    await flush();
    expect(calls.filter((c) => c.method === "provider.connections.list")).toHaveLength(2);
    expect(store.getState().providerConnections).toEqual(listed);
  });

  it("取得に失敗しても読み込み済みとして扱い、再試行のループを起こさない", async () => {
    const { store } = await liveStore(1, {
      "provider.connections.list": () => {
        throw new Error("unavailable");
      },
    });
    await expect(store.loadProviderConnections()).rejects.toThrow();
    expect(store.getState()).toMatchObject({ providerConnectionsLoaded: true, providerConnectionsLoading: false, providerConnections: [] });
  });

  it("test の確定結果は進行中だった古い list 応答で上書きされない", async () => {
    const slow = deferred<{ providers: ProviderConnectionView[]; checked_at_ms: number }>();
    const { store } = await liveStore(1, {
      "provider.connections.list": () => slow.promise,
      "provider.connections.test": () => ({ provider: conn("claude-cli", { detected_version: "v2.0.0" }), ok: true, message: "ok" }),
    });
    const loading = store.loadProviderConnections();
    await store.testProviderConnection("claude-cli");
    expect(store.getState().providerConnectionsLoading).toBe(false);
    slow.resolve({ providers: [conn("claude-cli", { usable: false })], checked_at_ms: 10 });
    await loading;
    expect(store.getState().providerConnections).toEqual([conn("claude-cli", { detected_version: "v2.0.0" })]);
  });

  it("切断をまたいで完了した update / test / list の応答は反映しない", async () => {
    const update = deferred<ProviderConnectionView>();
    const list = deferred<{ providers: ProviderConnectionView[]; checked_at_ms: number }>();
    const { store } = await liveStore(1, {
      "provider.connections.update": () => update.promise,
      "provider.connections.list": () => list.promise,
    });
    const updating = store.updateProviderConnection({ provider_id: "acp:codex", enabled: false });
    const loading = store.loadProviderConnections();
    store.onDisconnected();
    update.resolve(conn("acp:codex", { enabled: false }));
    list.resolve({ providers: [conn("acp:codex")], checked_at_ms: 10 });
    await updating;
    await loading;
    expect(store.getState()).toMatchObject({ providerConnections: [], providerConnectionsLoaded: false, providerConnectionsLoading: false });
  });

  it("リプレイ中の provider_connections_changed は replay_completed で 1 回の取得に集約する", async () => {
    const { store, calls } = await liveStore(1, {
      "provider.connections.list": () => ({ providers: [conn("claude-cli")], checked_at_ms: 5 }),
    });
    await store.loadProviderConnections();
    const listCalls = () => calls.filter((c) => c.method === "provider.connections.list").length;
    store.onDisconnected();
    store.onEnvelope(connected(5));
    expect(store.getState().isReplaying).toBe(true);
    for (const seq of [2, 3, 4]) store.onEnvelope(envelope(seq, { type: "provider_connections_changed", checked_at_ms: seq }));
    await flush();
    expect(listCalls()).toBe(1);
    store.onEnvelope(envelope(5, { type: "replay_completed", replayed_count: 3, up_to_seq_id: 5 }));
    await flush();
    expect(listCalls()).toBe(2);
  });

  it("API キーの保存・削除後は変更イベントを待たずに接続状態を取り直す", async () => {
    let hasKey = false;
    const { store, calls } = await liveStore(1, {
      "provider.connections.list": () => ({ providers: [conn("openai", { has_api_key: hasKey, usable: hasKey })], checked_at_ms: 5 }),
      "secret.set_provider_key": () => ((hasKey = true), { status: keyStatus(true, 1) }),
      "secret.delete_provider_key": () => ((hasKey = false), { status: keyStatus(false, 2) }),
    });
    await store.setProviderKey("openai", "sk-test-secret");
    expect(calls.filter((c) => c.method === "provider.connections.list")).toHaveLength(0);
    await store.loadProviderConnections();
    await store.setProviderKey("openai", "sk-test-secret");
    expect(store.getState().providerConnections[0]).toMatchObject({ has_api_key: true, usable: true });
    await store.deleteProviderKey("openai");
    expect(store.getState().providerConnections[0]).toMatchObject({ has_api_key: false, usable: false });
    expect(JSON.stringify(store.getState())).not.toContain("sk-test-secret");
  });

  it("updateProviderCli は結果をプロバイダー一覧へ反映し、未読込時は一覧取得も補完する", async () => {
    const updatedView = conn("claude-cli", {
      detected_version: "2.1.0",
      latest_version: "2.1.0",
      update_available: false,
      update_supported: true,
    });
    const { store, calls } = await liveStore(1, {
      "provider.connections.list": () => ({ providers: [updatedView, conn("acp:codex")], checked_at_ms: 40 }),
      "provider.connections.update_cli": () => ({
        provider_id: "claude-cli",
        ok: true,
        previous_version: "2.0.0",
        new_version: "2.1.0",
        command_display: "claude update",
        message: "updated",
        provider: updatedView,
      }),
    });

    const result = await store.updateProviderCli("claude-cli");
    expect(result.ok).toBe(true);
    expect(calls.find((c) => c.method === "provider.connections.update_cli")?.params).toEqual({
      provider_id: "claude-cli",
    });
    await flush();
    expect(calls.filter((c) => c.method === "provider.connections.list")).toHaveLength(1);
    expect(store.getState().providerConnections.find((p) => p.provider_id === "claude-cli")?.detected_version).toBe("2.1.0");
  });
});

describe("CoreStore v1.6: ワークスペース消失回復・ワークツリー解除", () => {
  it("refreshWorkspaces は workspace.list で一覧と順序を同期し、切断をまたぐ古い応答は破棄する", async () => {
    const delayed = deferred<{ workspaces: WorkspaceRecord[] }>();
    let useDelayed = false;
    const missingWs: WorkspaceRecord = { ...workspace, root_missing: true };
    const { store } = await liveStore(1, {
      "workspace.list": () => (useDelayed ? delayed.promise : { workspaces: [missingWs] }),
    });

    const refreshed = await store.refreshWorkspaces();
    expect(refreshed[0]?.root_missing).toBe(true);
    expect(store.getState().workspaces[workspace.workspace_id]?.root_missing).toBe(true);

    useDelayed = true;
    const stale = store.refreshWorkspaces();
    store.onDisconnected();
    delayed.resolve({ workspaces: [] });
    await stale;
    expect(store.getState().workspaceOrder).toEqual([workspace.workspace_id]);
  });

  it("rebindWorkspace は再紐づけ後にセッション一覧とワークツリーを更新する", async () => {
    const reboundWs: WorkspaceRecord = {
      ...workspace,
      root_path: "/repos/moved-repo",
      root_missing: false,
      is_git_repo: true,
    };
    const reboundSession: SessionSummary = {
      ...session,
      target: { kind: "local", working_dir: "/repos/moved-repo" },
    };
    const { store, calls } = await liveStore(1, {
      "workspace.rebind": () => reboundWs,
      "session.list": () => ({ sessions: [reboundSession] }),
      "worktree.list": () => ({
        worktrees: [{ path: "/repos/moved-repo", branch: "main", is_main: true, is_bare: false, is_detached: false }],
      }),
    });
    calls.length = 0;

    const result = await store.rebindWorkspace({
      workspace_id: workspace.workspace_id,
      new_root_path: "/repos/moved-repo",
      update_name: true,
    });
    await flush();

    expect(result.root_path).toBe("/repos/moved-repo");
    expect(calls.find((c) => c.method === "workspace.rebind")?.params).toEqual({
      workspace_id: workspace.workspace_id,
      new_root_path: "/repos/moved-repo",
      update_name: true,
    });
    expect(store.getState().workspaces[workspace.workspace_id]?.root_path).toBe("/repos/moved-repo");
    expect(store.getState().sessions[session.session_id]?.target).toEqual({
      kind: "local",
      working_dir: "/repos/moved-repo",
    });
    expect(store.getState().worktreesByWorkspace[workspace.workspace_id]?.[0]?.path).toBe("/repos/moved-repo");
  });

  it("clearSessionWorktree は clear_worktree_path: true を送りセッション状態を更新する", async () => {
    const clearedSession: SessionSummary = { ...session, worktree_path: undefined };
    const { store, calls } = await liveStore(1, {
      "session.update": () => clearedSession,
    });
    calls.length = 0;

    const updated = await store.clearSessionWorktree(session.session_id);
    expect(updated.worktree_path).toBeUndefined();
    expect(calls.find((c) => c.method === "session.update")?.params).toEqual({
      session_id: session.session_id,
      update_project: false,
      update_model: false,
      update_reasoning_effort: false,
      clear_worktree_path: true,
    });
  });

  it("refreshWorkspaces は消えたワークスペースの関連状態を掃除し、並行リクエストの古い応答を破棄する", async () => {
    const slow = deferred<{ workspaces: WorkspaceRecord[] }>();
    const fast = deferred<{ workspaces: WorkspaceRecord[] }>();
    let callCount = 0;
    const { store } = await liveStore(1, {
      "workspace.list": () => (++callCount === 1 ? slow.promise : fast.promise),
    });

    const first = store.refreshWorkspaces();
    const second = store.refreshWorkspaces();
    fast.resolve({ workspaces: [] });
    await second;
    expect(store.getState().workspaceOrder).toEqual([]);
    expect(store.getState().sessions[session.session_id]).toBeUndefined();
    expect(store.getState().worktreesByWorkspace[workspace.workspace_id]).toBeUndefined();

    // 先に開始して遅れて返った応答は破棄される
    slow.resolve({ workspaces: [workspace] });
    await first;
    expect(store.getState().workspaceOrder).toEqual([]);
  });

  it("rebindWorkspace は非 Git 化時に進行中 worktree.list を無効化し古い worktree 再書込を防ぐ", async () => {
    const pendingWt = deferred<{ worktrees: { path: string; branch: string; is_main: boolean; is_bare: boolean; is_detached: boolean }[] }>();
    const nonGitWs: WorkspaceRecord = {
      ...workspace,
      root_path: "/repos/plain-dir",
      is_git_repo: false,
      root_missing: false,
      updated_at_ms: workspace.updated_at_ms + 10,
    };
    const { store } = await liveStore(1, {
      "worktree.list": () => pendingWt.promise,
      "workspace.rebind": () => nonGitWs,
      "session.list": () => ({ sessions: [] }),
    });

    const staleWt = store.refreshWorktrees(workspace.workspace_id);
    await store.rebindWorkspace({ workspace_id: workspace.workspace_id, new_root_path: "/repos/plain-dir" });
    pendingWt.resolve({
      worktrees: [{ path: "/repos/old-git", branch: "main", is_main: true, is_bare: false, is_detached: false }],
    });
    await staleWt;

    expect(store.getState().workspaces[workspace.workspace_id]?.is_git_repo).toBe(false);
    expect(store.getState().worktreesByWorkspace[workspace.workspace_id]).toBeUndefined();
  });

  it("clearSessionWorktree は切断をまたぐ古い応答を破棄する", async () => {
    const delayed = deferred<SessionSummary>();
    const { store } = await liveStore(1, {
      "session.update": () => delayed.promise,
    });

    const stale = store.clearSessionWorktree(session.session_id);
    store.onDisconnected();
    delayed.resolve({ ...session, title: "古い更新", worktree_path: undefined });
    await stale;

    expect(store.getState().sessions[session.session_id]?.title).toBe(session.title);
  });

  it("未フォーカスセッションの running→idle 遷移と turn_finished(completed) を unreadReplySessions に記録し、フォーカス・既読・削除で消す", async () => {
    const { store } = await liveStore(1);
    const sid = session.session_id;

    // 初期ハイドレーションの idle セッションは返答待ちに入らない
    expect(store.getState().unreadReplySessions).toEqual({});

    // フォーカス中セッションの完了は記録しない
    store.setFocusedSession(sid);
    store.onEnvelope({ seq_id: 2, timestamp_ms: 200, event: { type: "session_updated", session: { ...session, status: "running" } } });
    store.onEnvelope({ seq_id: 3, timestamp_ms: 300, event: { type: "session_updated", session: { ...session, status: "idle" } } });
    expect(store.getState().unreadReplySessions).toEqual({});

    // フォーカスを外した状態で running → idle になると記録され、Pending 件数にも合算される
    store.setFocusedSession(null);
    store.onEnvelope({ seq_id: 4, timestamp_ms: 400, event: { type: "session_updated", session: { ...session, status: "running" } } });
    store.onEnvelope({ seq_id: 5, timestamp_ms: 500, event: { type: "session_updated", session: { ...session, status: "idle" } } });
    expect(store.getState().unreadReplySessions).toEqual({ [sid]: 500 });
    expect(selectPendingAttentionCount(store.getState())).toBe(1);

    // markSessionRead で解除される
    store.markSessionRead(sid);
    expect(store.getState().unreadReplySessions).toEqual({});
    expect(selectPendingAttentionCount(store.getState())).toBe(0);

    // turn_finished(completed) でも記録され、setFocusedSession で自動既読になる
    store.onEnvelope({
      seq_id: 6,
      timestamp_ms: 600,
      event: { type: "agent_event", session_id: sid, event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } },
    });
    expect(store.getState().unreadReplySessions).toEqual({ [sid]: 600 });
    store.setFocusedSession(sid);
    expect(store.getState().unreadReplySessions).toEqual({});

    // session_deleted でも掃除される
    store.setFocusedSession(null);
    store.onEnvelope({
      seq_id: 7,
      timestamp_ms: 700,
      event: { type: "agent_event", session_id: sid, event: { kind: "turn_finished", turn_id: "t2", stop_reason: "completed" } },
    });
    expect(store.getState().unreadReplySessions[sid]).toBe(700);
    store.onEnvelope({ seq_id: 8, timestamp_ms: 800, event: { type: "session_deleted", session_id: sid, workspace_id: workspace.workspace_id } });
    expect(store.getState().unreadReplySessions[sid]).toBeUndefined();
  });

  it("未処理の要対応があるセッションの返答待ちは Pending 件数へ二重に数えない", async () => {
    const { store } = await liveStore(1);
    store.onEnvelope(envelope(2, { type: "session_updated", session: { ...session, status: "running" } }));
    store.onEnvelope(
      envelope(3, {
        type: "attention_created",
        item: {
          attention_id: "q1",
          workspace_id: "w1",
          session_id: "s1",
          kind: "clarification_question",
          status: "pending",
          title: "確認",
          options: [],
          blocked_downstream_count: 0,
          created_at_ms: 3,
        },
      }),
    );
    store.onEnvelope(envelope(4, { type: "session_updated", session: { ...session, status: "idle" } }));
    expect(store.getState().unreadReplySessions).toEqual({ s1: 4 });
    expect(selectPendingAttentionCount(store.getState())).toBe(1);
  });

  it.each([
    ["user_message", { kind: "user_message", turn_id: "t1", content: "hello" }],
    ["turn_started", { kind: "turn_started", turn_id: "t1" }],
  ] satisfies [string, NormalizedAgentEvent][])("sendTurn は送信内容を即座に保持し、%s の到着と同じ更新で消す", async (_kind, event) => {
    const sending = deferred<unknown>();
    const { store } = await liveStore(0, { "session.send_turn": () => sending.promise });
    const sent = store.sendTurn("s1", "hello");
    expect(store.getState().pendingSends.s1).toMatchObject({ prompt: "hello", attachments: [] });

    const snapshots: [boolean, number][] = [];
    store.subscribe(() => {
      const state = store.getState();
      snapshots.push([state.pendingSends.s1 !== undefined, state.sessionTurns.s1.items.length]);
    });
    store.onEnvelope(agent(1, event));
    expect(snapshots).toEqual([[false, 1]]);

    sending.resolve({});
    await sent;
    expect(store.getState().pendingSends).toEqual({});
  });

  it("sendTurn が失敗したら送信中の保持を消してエラーを伝える", async () => {
    const { store } = await liveStore(0, {
      "session.send_turn": () => {
        throw new Error("send failed");
      },
    });
    await expect(store.sendTurn("s1", "hello")).rejects.toThrow("send failed");
    expect(store.getState().pendingSends).toEqual({});
  });

  it("steerTurn は添付・推論レベルを付けて session.steer を呼び、送信中の保持を作らず結果と失敗をそのまま返す", async () => {
    const result = { turn_id: "t1", accepted_seq_id: 7, delivery: "steered" };
    let fails = false;
    const { store, calls } = await liveStore(0, {
      "session.steer": () => {
        if (fails) throw new Error("steer failed");
        return result;
      },
    });
    const attachments = [{ source: "staged" as const, attachment_id: "att-1" }];
    await expect(store.steerTurn("s1", "追加", { attachments, reasoning_effort: "high" })).resolves.toEqual(result);
    expect(calls.filter((c) => c.method === "session.steer").map((c) => c.params)).toEqual([
      { session_id: "s1", prompt: "追加", attachments, reasoning_effort: "high" },
    ]);
    expect(store.getState().pendingSends).toEqual({});
    fails = true;
    await expect(store.steerTurn("s1", "追加")).rejects.toThrow("steer failed");
  });

  it("hydrate の孤児掃除・未知セッション無視・peer running 解除・cancelled ターン抑止が正しく動く", async () => {
    let sessionsResp: SessionSummary[] = [session];
    const { store } = await liveStore(1, {
      "session.list": () => ({ sessions: sessionsResp }),
      "peer_group.status": () => ({
        local_peer: { peer_id: "pc_local", display_name: "Local", platform: "windows", app_version: "1.7" },
        group: { group_id: "g1", name: "Group", created_at_ms: 1 },
        members: [
          { peer_id: "pc_local", display_name: "Local", platform: "windows", app_version: "1.7", is_self: true, status: "connected" },
          { peer_id: "p1", display_name: "Remote PC", platform: "macos", app_version: "1.7", is_self: false, status: "connected" },
        ],
        peer_workspaces: [],
        peer_sessions: [],
        peer_attentions: [],
      }),
    });
    const sid = session.session_id;

    // 1. 未知セッション ID の turn_finished は unreadReplySessions に入らない
    store.onEnvelope({
      seq_id: 2,
      timestamp_ms: 200,
      event: {
        type: "agent_event",
        session_id: "s_unknown",
        event: { kind: "turn_finished", turn_id: "t_unknown", stop_reason: "completed" },
      },
    });
    expect(store.getState().unreadReplySessions).toEqual({});

    // 2. turn_finished(cancelled) 直後の running → idle は unread にしない
    store.onEnvelope({ seq_id: 3, timestamp_ms: 300, event: { type: "session_updated", session: { ...session, status: "running" } } });
    store.onEnvelope({
      seq_id: 4,
      timestamp_ms: 400,
      event: { type: "agent_event", session_id: sid, event: { kind: "turn_finished", turn_id: "t_cancel", stop_reason: "cancelled" } },
    });
    store.onEnvelope({ seq_id: 5, timestamp_ms: 500, event: { type: "session_updated", session: { ...session, status: "idle" } } });
    expect(store.getState().unreadReplySessions).toEqual({});

    // 3. peer_session_updated の running → idle で記録され、再 running で解除される
    const peerSid = formatPeerScopedId("p1", "s_remote");
    const peerSession: SessionSummary = {
      ...session,
      session_id: peerSid,
      workspace_id: formatPeerScopedId("p1", "w_remote"),
      status: "running",
    };
    store.onEnvelope({
      seq_id: 6,
      timestamp_ms: 600,
      event: { type: "peer_session_updated", peer_id: "p1", peer_name: "Remote PC", session: peerSession },
    });
    store.onEnvelope({
      seq_id: 7,
      timestamp_ms: 700,
      event: { type: "peer_session_updated", peer_id: "p1", peer_name: "Remote PC", session: { ...peerSession, status: "idle" } },
    });
    expect(store.getState().unreadReplySessions[peerSid]).toBe(700);
    store.onEnvelope({
      seq_id: 8,
      timestamp_ms: 800,
      event: { type: "peer_session_updated", peer_id: "p1", peer_name: "Remote PC", session: { ...peerSession, status: "running" } },
    });
    expect(store.getState().unreadReplySessions[peerSid]).toBeUndefined();

    // 4. 再ハイドレーション時、消えたセッション ID は unreadReplySessions から掃除される
    store.onEnvelope({
      seq_id: 9,
      timestamp_ms: 900,
      event: { type: "agent_event", session_id: sid, event: { kind: "turn_finished", turn_id: "t_done", stop_reason: "completed" } },
    });
    expect(store.getState().unreadReplySessions[sid]).toBe(900);
    sessionsResp = [];
    store.onDisconnected();
    store.onEnvelope(connected(1));
    await flush();
    expect(store.getState().unreadReplySessions).toEqual({});
  });

  it("peerProvidersByPeer のハイドレーション・スナップショット同期・オフライン/退出クリア・旧版互換が動く", async () => {
    const remoteProvider = {
      provider_id: "acp:codex",
      driver_id: "acp:codex",
      kind: "plan_cli" as const,
      auth_layer: "plan_cli" as const,
      default_display_name: "Codex",
      display_name: "Codex",
      enabled: true,
      usable: true,
      installed: true,
      update_supported: false,
      usage_access_enabled: true,
      has_api_key: false,
      auth_status: { status: "authenticated" as const },
      available_models: [
        {
          model_id: "gpt-5.4",
          display_name: "GPT-5.4",
          provider_id: "acp:codex",
          driver_id: "acp:codex",
          supports_reasoning: true,
          context_window_tokens: 400_000,
          is_default: true,
          source: "live_probe",
        },
      ],
      default_model_id: "gpt-5.4",
      default_reasoning_effort: "high",
      checked_at_ms: 100,
    };
    const group = {
      group_id: "g1",
      name: "Team",
      role: "owner" as const,
      coordinator_url: "http://127.0.0.1:9000",
      candidate_urls: [],
      lan_enabled: false,
      created_at_ms: 1,
      updated_at_ms: 1,
    };
    const localPeer = {
      peer_id: "pc_local",
      display_name: "Local",
      detected_lan_urls: [],
      lan_listener_active: false,
    };
    const { store } = await liveStore(1, {
      "peer_group.status": () => ({
        local_peer: localPeer,
        group,
        members: [
          { peer_id: "pc_local", display_name: "Local", role: "owner", is_self: true, status: "online", workspace_count: 0, session_count: 0, drivers: [] },
          { peer_id: "p_online", display_name: "Online PC", role: "member", is_self: false, status: "online", workspace_count: 0, session_count: 0, drivers: [] },
          { peer_id: "p_offline", display_name: "Offline PC", role: "member", is_self: false, status: "offline", workspace_count: 0, session_count: 0, drivers: [] },
        ],
        peer_workspaces: [],
        peer_sessions: [],
        peer_attentions: [],
        peer_provider_connections: {
          pc_local: [remoteProvider],
          p_online: [remoteProvider],
          p_offline: [remoteProvider],
        },
      }),
    });

    // ハイドレーション時: online な非 self ピアのみ保持される
    expect(store.getState().peerProvidersByPeer).toEqual({ p_online: [remoteProvider] });

    // peer_snapshot_synced で provider_connections を更新できる
    const updatedProvider = { ...remoteProvider, default_model_id: "gpt-5.3-codex" };
    store.onEnvelope(
      envelope(2, {
        type: "peer_snapshot_synced",
        peer_id: "p_online",
        peer_name: "Online PC",
        workspaces: [],
        sessions: [],
        drivers: [],
        attentions: [],
        provider_connections: [updatedProvider],
      }),
    );
    expect(store.getState().peerProvidersByPeer.p_online).toEqual([updatedProvider]);

    // 旧版ピア相当（provider_connections 欠落）の peer_snapshot_synced は当該キーを削除してフォールバックへ戻す
    store.onEnvelope(
      envelope(3, {
        type: "peer_snapshot_synced",
        peer_id: "p_online",
        peer_name: "Online PC",
        workspaces: [],
        sessions: [],
        drivers: [],
        attentions: [],
      }),
    );
    expect(store.getState().peerProvidersByPeer.p_online).toBeUndefined();

    // 再度セットしたあと、peer_group_changed で同一グループ・online 維持なら保持、offline 化でクリア、退出で全クリア
    store.onEnvelope(
      envelope(4, {
        type: "peer_snapshot_synced",
        peer_id: "p_online",
        peer_name: "Online PC",
        workspaces: [],
        sessions: [],
        drivers: [],
        attentions: [],
        provider_connections: [updatedProvider],
      }),
    );
    store.onEnvelope(
      envelope(5, {
        type: "peer_group_changed",
        local_peer: localPeer,
        group,
        members: [
          { peer_id: "pc_local", display_name: "Local", role: "owner", is_self: true, status: "online", workspace_count: 0, session_count: 0, drivers: [] },
          { peer_id: "p_online", display_name: "Online PC", role: "member", is_self: false, status: "online", workspace_count: 0, session_count: 0, drivers: [] },
        ],
      }),
    );
    expect(store.getState().peerProvidersByPeer.p_online).toEqual([updatedProvider]);

    store.onEnvelope(
      envelope(6, {
        type: "peer_group_changed",
        local_peer: localPeer,
        group,
        members: [
          { peer_id: "pc_local", display_name: "Local", role: "owner", is_self: true, status: "online", workspace_count: 0, session_count: 0, drivers: [] },
          { peer_id: "p_online", display_name: "Online PC", role: "member", is_self: false, status: "offline", workspace_count: 0, session_count: 0, drivers: [] },
        ],
      }),
    );
    expect(store.getState().peerProvidersByPeer).toEqual({});

    store.onEnvelope(
      envelope(7, {
        type: "peer_group_changed",
        local_peer: localPeer,
        members: [],
      }),
    );
    expect(store.getState().peerProvidersByPeer).toEqual({});
  });
});
