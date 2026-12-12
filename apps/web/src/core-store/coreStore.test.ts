import type {
  DaemonEvent,
  NormalizedAgentEvent,
  PersistedSessionEvent,
  SessionEventsParams,
  SessionSummary,
  WorkspaceRecord,
  WsServerEnvelope,
} from "@nexum/rpc-types";
import { describe, expect, it, vi } from "vitest";
import type { RpcCaller, RpcMethod } from "../daemon-client";
import { CoreStore } from "./coreStore";
import { totalUsage } from "./timeline";

const workspace: WorkspaceRecord = {
  workspace_id: "w1",
  name: "repo",
  root_path: "/work/repo",
  is_git_repo: true,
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
      expect.arrayContaining(["workspace.list", "driver.list", "session.list", "pty.list", "worktree.list"]),
    );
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
    expect(turn.parts).toEqual([
      { kind: "thought", text: "think more" },
      { kind: "text", text: "Hi there" },
      { kind: "tool", callId: "c1" },
      { kind: "text", text: "Done." },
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
        if (fail) throw new Error("db busy");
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
      lastError: "db busy",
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
        if (fail) throw new Error("io");
        return { events: [persisted(1, { kind: "text_delta", turn_id: "t1", delta: "ok" })], has_more: false };
      },
    });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(0));
    await flush();
    await store.ensureSessionEvents("s1");
    expect(store.getState().sessionLoadErrors.s1).toBe("io");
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
