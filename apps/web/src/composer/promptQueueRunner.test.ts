import type {
  DaemonEvent,
  DriverDescriptor,
  PeerGroupStatusResult,
  SessionSummary,
  WorkspaceRecord,
  WsServerEnvelope,
} from "@nexum/rpc-types";
import { describe, expect, it, vi } from "vitest";
import { CoreStore, formatPeerScopedId } from "../core-store/coreStore";
import type { RpcCaller, RpcMethod } from "../daemon-client";
import { DaemonRpcError } from "../daemon-client/http";
import { getActiveQueueItemId, sessionSupportsMidTurnSteer } from "./promptQueueRunner";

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

function makeDriver(driverId: string, supportsSteer: boolean): DriverDescriptor {
  return {
    driver_id: driverId,
    display_name: driverId,
    capabilities: {
      supports_streaming: true,
      supports_native_resume: true,
      supports_fork_session: false,
      supports_cancel: true,
      supports_remote_target: false,
      auth_layer: "plan_cli",
      supports_mid_turn_steer: supportsSteer,
    },
    availability: { available: true },
  };
}

function makeSession(overrides: Partial<SessionSummary> = {}): SessionSummary {
  return {
    session_id: "s1",
    workspace_id: "w1",
    driver_id: "acp:agy",
    title: "Session 1",
    status: "running",
    target: { kind: "local", working_dir: "/work/repo" },
    sort_order: 0,
    project_sort_order: 0,
    created_at_ms: 1,
    updated_at_ms: 1,
    ...overrides,
  };
}

type Handlers = Partial<Record<RpcMethod, (params: unknown) => unknown>>;

async function createHydratedStore(options: {
  drivers?: DriverDescriptor[];
  sessions?: SessionSummary[];
  peerStatus?: PeerGroupStatusResult;
  handlers?: Handlers;
} = {}) {
  const calls: { method: string; params: unknown }[] = [];
  const handlers: Handlers = {
    "workspace.list": () => ({ workspaces: [workspace] }),
    "driver.list": () => ({ drivers: options.drivers ?? [makeDriver("acp:agy", true)] }),
    "session.list": () => ({ sessions: options.sessions ?? [makeSession()] }),
    "pty.list": () => ({ ptys: [] }),
    "attention.list": () => ({ items: [] }),
    "worktree.list": () => ({ worktrees: [] }),
    "session.events": () => ({ events: [], has_more: false }),
    "session.steer": () => ({ turn_id: "t1", accepted_seq_id: 1, delivery: "steered" }),
    "session.send_turn": () => ({}),
    ...(options.peerStatus ? { "peer_group.status": () => options.peerStatus } : {}),
    ...options.handlers,
  };
  const rpc = (async (method: RpcMethod, params?: unknown) => {
    calls.push({ method, params });
    const handler = handlers[method];
    if (!handler) throw new Error(`unexpected rpc ${method}`);
    return handler(params);
  }) as RpcCaller;

  const store = new CoreStore(rpc);
  let seq = 1;
  const emit = (event: DaemonEvent) => {
    const env: WsServerEnvelope = { seq_id: seq++, timestamp_ms: seq, event };
    store.onEnvelope(env);
  };
  emit({ type: "connected", server_version: "0.2", current_seq_id: 0 });
  await new Promise((resolve) => setTimeout(resolve, 0));
  return { store, calls, emit };
}

function makePeerStatus(
  peerId: string,
  drivers: DriverDescriptor[],
  sessions: SessionSummary[],
): PeerGroupStatusResult {
  return {
    local_peer: { peer_id: "self-peer", display_name: "Self", detected_lan_urls: [], lan_listener_active: false },
    group: {
      group_id: "g1",
      name: "Test Group",
      role: "owner",
      coordinator_url: "https://example.invalid",
      candidate_urls: [],
      lan_enabled: false,
      created_at_ms: 1,
      updated_at_ms: 1,
    },
    members: [
      {
        peer_id: "self-peer",
        display_name: "Self",
        role: "owner",
        is_self: true,
        status: "online",
        workspace_count: 1,
        session_count: 1,
        drivers: [],
      },
      {
        peer_id: peerId,
        display_name: "Peer 1",
        role: "member",
        is_self: false,
        status: "online",
        workspace_count: 1,
        session_count: sessions.length,
        drivers,
      },
    ],
    peer_workspaces: [],
    peer_sessions: sessions.map((session) => ({ peer_id: peerId, peer_name: "Peer 1", session })),
    peer_attentions: [],
  };
}

describe("promptQueueRunner 実行中ステアリングドレイン", () => {
  it("sessionSupportsMidTurnSteer がローカルとピア双方のドライバー能力を正しく判定する", async () => {
    const peerSid = formatPeerScopedId("peer-1", "s-peer");
    const peerWid = formatPeerScopedId("peer-1", "w-peer");
    const { store } = await createHydratedStore({
      drivers: [makeDriver("acp:agy", true), makeDriver("acp:gemini", false)],
      sessions: [
        makeSession({ session_id: "s-agy", driver_id: "acp:agy" }),
        makeSession({ session_id: "s-gem", driver_id: "acp:gemini" }),
      ],
      peerStatus: makePeerStatus(
        "peer-1",
        [makeDriver("acp:agy", true), makeDriver("acp:opencode", false)],
        [makeSession({ session_id: peerSid, workspace_id: peerWid, driver_id: "acp:agy" })],
      ),
    });

    const state = store.getState();
    expect(sessionSupportsMidTurnSteer(state, "s-agy")).toBe(true);
    expect(sessionSupportsMidTurnSteer(state, "s-gem")).toBe(false);
    expect(sessionSupportsMidTurnSteer(state, peerSid)).toBe(true);
    expect(sessionSupportsMidTurnSteer(state, "unknown")).toBe(false);
  });

  it("実行中セッションの tool_call_completed で先頭から FIFO 連続ステアリングドレインし成功後のみ削除する", async () => {
    const { store, calls, emit } = await createHydratedStore();
    const runner = await store.getQueueRunner();
    try {
      store.enqueuePrompt("s1", { id: "q1", prompt: "追加1", attachments: [], createdAtMs: 1, reasoningEffort: "high" }, false);
      store.enqueuePrompt("s1", { id: "q2", prompt: "追加2", attachments: [], createdAtMs: 2 }, false);

      emit({
        type: "agent_event",
        session_id: "s1",
        event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false },
      });

      await vi.waitFor(() => expect(store.getState().queuedPrompts.s1).toBeUndefined());
      const steerCalls = calls.filter((c) => c.method === "session.steer");
      expect(steerCalls.map((c) => c.params)).toEqual([
        { session_id: "s1", prompt: "追加1", reasoning_effort: "high" },
        { session_id: "s1", prompt: "追加2" },
      ]);
      expect(calls.filter((c) => c.method === "session.send_turn")).toEqual([]);
    } finally {
      runner.dispose();
    }
  });

  it("steerTurn の conflict は一時停止せず先頭に保持し次の境界で自動再試行し、非 conflict エラー時のみ一時停止する", async () => {
    const conflict = () => new DaemonRpcError({ code: "conflict", message: "turn not ready" });
    const steerMock = vi
      .fn()
      .mockRejectedValueOnce(conflict())
      .mockResolvedValueOnce({ turn_id: "t1", accepted_seq_id: 2, delivery: "steered" })
      .mockRejectedValueOnce(new Error("network broken"));

    const { store, emit } = await createHydratedStore({
      handlers: { "session.steer": steerMock },
    });
    const runner = await store.getQueueRunner();
    try {
      store.enqueuePrompt("s1", { id: "q1", prompt: "再試行1", attachments: [], createdAtMs: 1 }, false);
      store.enqueuePrompt("s1", { id: "q2", prompt: "エラー2", attachments: [], createdAtMs: 2 }, false);

      // 1回目: conflict -> 一時停止せず先頭に保持
      emit({
        type: "agent_event",
        session_id: "s1",
        event: { kind: "turn_started", turn_id: "t1" },
      });
      await vi.waitFor(() => expect(steerMock).toHaveBeenCalledTimes(1));
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(store.getState().pausedQueueSessions.s1).toBeUndefined();
      expect(store.getState().queuedPrompts.s1?.map((i) => i.id)).toEqual(["q1", "q2"]);

      // 2回目: tool_call_completed -> q1 成功削除、続けて q2 が非 conflict エラーで一時停止
      emit({
        type: "agent_event",
        session_id: "s1",
        event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false },
      });
      await vi.waitFor(() => expect(store.getState().pausedQueueSessions.s1).toBe(true));
      expect(steerMock).toHaveBeenCalledTimes(3);
      expect(store.getState().queuedPrompts.s1?.map((i) => i.id)).toEqual(["q2"]);
      expect(store.getState().queueErrors.s1).toContain("network broken");
    } finally {
      runner.dispose();
    }
  });

  it("ユーザー明示一時停止中のキューは running / tool_call_completed / turn_started で勝手に自動再開しない", async () => {
    const steerMock = vi.fn().mockResolvedValue({ turn_id: "t1", accepted_seq_id: 1, delivery: "steered" });
    const { store, emit } = await createHydratedStore({
      handlers: { "session.steer": steerMock },
    });
    const runner = await store.getQueueRunner();
    try {
      store.enqueuePrompt("s1", { id: "q1", prompt: "一時停止中", attachments: [], createdAtMs: 1 }, false);
      store.setQueuePaused("s1", true);

      emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_started", turn_id: "t1" } });
      emit({
        type: "agent_event",
        session_id: "s1",
        event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false },
      });
      emit({ type: "session_updated", session: makeSession({ status: "running" }) });
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(steerMock).not.toHaveBeenCalled();
      expect(store.getState().pausedQueueSessions.s1).toBe(true);
      expect(store.getState().queuedPrompts.s1?.map((i) => i.id)).toEqual(["q1"]);
    } finally {
      runner.dispose();
    }
  });

  it("非ステア対応ドライバーでは実行中イベントで steer を呼ばず turn_finished でのみ send_turn する", async () => {
    const { store, calls, emit } = await createHydratedStore({
      drivers: [makeDriver("acp:gemini", false)],
      sessions: [makeSession({ driver_id: "acp:gemini", status: "running" })],
    });
    const runner = await store.getQueueRunner();
    try {
      store.enqueuePrompt("s1", { id: "q1", prompt: "待機入力", attachments: [], createdAtMs: 1 }, false);

      emit({
        type: "agent_event",
        session_id: "s1",
        event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false },
      });
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(calls.filter((c) => c.method === "session.steer")).toEqual([]);
      expect(calls.filter((c) => c.method === "session.send_turn")).toEqual([]);

      emit({
        type: "agent_event",
        session_id: "s1",
        event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" },
      });
      await vi.waitFor(() => expect(store.getState().queuedPrompts.s1).toBeUndefined());
      expect(calls.filter((c) => c.method === "session.send_turn")).toHaveLength(1);
    } finally {
      runner.dispose();
    }
  });

  it("ピアセッションの peer_agent_event / peer_session_updated でも実行中ステアリングドレインが動作する", async () => {
    const peerSid = formatPeerScopedId("peer-1", "s-peer");
    const peerWid = formatPeerScopedId("peer-1", "w-peer");
    const { store, calls, emit } = await createHydratedStore({
      peerStatus: makePeerStatus(
        "peer-1",
        [makeDriver("acp:agy", true)],
        [makeSession({ session_id: peerSid, workspace_id: peerWid, driver_id: "acp:agy", status: "running" })],
      ),
    });
    const runner = await store.getQueueRunner();
    try {
      store.enqueuePrompt(peerSid, { id: "pq1", prompt: "ピア追加", attachments: [], createdAtMs: 1 }, false);
      emit({
        type: "peer_agent_event",
        peer_id: "peer-1",
        session_id: peerSid,
        event: { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false },
      });

      await vi.waitFor(() => expect(store.getState().queuedPrompts[peerSid]).toBeUndefined());
      expect(calls.filter((c) => c.method === "session.steer").map((c) => c.params)).toEqual([
        { session_id: peerSid, prompt: "ピア追加" },
      ]);
    } finally {
      runner.dispose();
    }
  });

  it("現在送出中のキュー項目 ID をセッション単位で追跡し完了時に解除する", async () => {
    let resolveSend!: () => void;
    const sendPromise = new Promise<void>((resolve) => {
      resolveSend = resolve;
    });
    const { store, emit } = await createHydratedStore({
      drivers: [makeDriver("acp:gemini", false)],
      sessions: [makeSession({ driver_id: "acp:gemini", status: "running" })],
      handlers: {
        "session.send_turn": async () => {
          await sendPromise;
          return {};
        },
      },
    });
    const runner = await store.getQueueRunner();
    try {
      store.enqueuePrompt(
        "s1",
        {
          id: "q-att",
          prompt: "",
          attachments: [{ source: "staged", attachment_id: "att-1" }],
          createdAtMs: 1,
        },
        false,
      );
      expect(getActiveQueueItemId(store, "s1")).toBeNull();

      emit({
        type: "agent_event",
        session_id: "s1",
        event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" },
      });

      await vi.waitFor(() => expect(getActiveQueueItemId(store, "s1")).toBe("q-att"));
      expect(getActiveQueueItemId(store, "s2")).toBeNull();

      resolveSend();
      await vi.waitFor(() => expect(getActiveQueueItemId(store, "s1")).toBeNull());
      expect(store.getState().queuedPrompts.s1).toBeUndefined();
    } finally {
      runner.dispose();
    }
  });
});
