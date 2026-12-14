import type { AttentionItem, CanvasGetGraphResult, LeaseRecord, WorkflowLeaseBadge, WorkflowNode } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import type { ComponentType, ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  getAppearanceSettings,
  resetAppearanceSettingsForTests,
  saveBackgroundImage,
  setBackgroundMode,
} from "../appearance/appearanceStore";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import { registerCanvasNodeExtension, unregisterCanvasNodeExtension } from "../extensions";
import "../i18n";
import WorkflowCanvasView from "./WorkflowCanvasView";

interface FlowNode {
  id: string;
  type: string;
  position: { x: number; y: number };
  selected?: boolean;
  data: Record<string, unknown>;
}

interface FlowProps {
  children?: ReactNode;
  nodes: FlowNode[];
  nodeTypes: Record<string, ComponentType<{ id: string; data: unknown; selected: boolean; type: string }>>;
  proOptions?: unknown;
  onNodesChange: (changes: { applyTo: (nodes: FlowNode[]) => FlowNode[] }) => void;
  onNodeDragStart: (event: unknown, node: { id: string }) => void;
  onNodeDragStop: (event: unknown, node: { id: string }) => void;
  onMoveEnd: (event: unknown, viewport: { x: number; y: number; zoom: number }) => void;
}

const flow = vi.hoisted(() => ({ props: null as unknown as FlowProps, nodeEvents: [] as string[] }));

vi.mock("@xyflow/react", () => ({
  ReactFlow: (props: FlowProps) => {
    flow.props = props;
    return (
      <div data-testid="flow">
        {props.nodes.map((node) => {
          const Component = props.nodeTypes[node.type];
          return (
            // React Flow はノード要素のポインタ操作で選択・ドラッグを始めるため、親へ届いた操作を記録する。
            <div
              key={node.id}
              data-testid={`node-${node.id}`}
              data-type={node.type}
              onClick={(e) => flow.nodeEvents.push(e.type)}
              onMouseDown={(e) => flow.nodeEvents.push(e.type)}
              onPointerDown={(e) => flow.nodeEvents.push(e.type)}
            >
              <Component id={node.id} data={node.data} selected={Boolean(node.selected)} type={node.type} />
            </div>
          );
        })}
        {props.children}
      </div>
    );
  },
  Background: () => <div data-testid="flow-background" />,
  Controls: () => null,
  Handle: () => null,
  Position: { Top: "top", Bottom: "bottom" },
}));

function node(id: string, overrides: Partial<WorkflowNode> = {}): WorkflowNode {
  return {
    node_id: id,
    node_type: "session",
    title: `node ${id}`,
    tone: "running",
    session_status: "running",
    pending_attention_count: 0,
    ...overrides,
  };
}

function attention(id: string, sessionId: string, overrides: Partial<AttentionItem> = {}): AttentionItem {
  return {
    attention_id: id,
    workspace_id: "w1",
    session_id: sessionId,
    kind: "tool_approval",
    status: "pending",
    title: `approve ${id}`,
    options: [],
    blocked_downstream_count: 0,
    created_at_ms: 1,
    ...overrides,
  };
}

const revokedLease: LeaseRecord = {
  lease_id: "",
  key: { target_id: "t1", os_user: "deploy", scope: "*" },
  state: "revoked",
  lease_epoch: 3,
  owner_daemon_id: "d1",
  holder_label: "stage",
  conflict_policy: "auto_queue",
  ttl_ms: 1,
  grace_period_ms: 1,
  created_at_ms: 1,
  updated_at_ms: 2,
};

let revokeGate: Promise<void> | null = null;

function badge(overrides: Partial<WorkflowLeaseBadge> = {}): WorkflowLeaseBadge {
  return {
    lease_id: "l1",
    target_id: "t1",
    target_name: "gpu-01",
    os_user: "deploy",
    scope: "*",
    state: "active",
    lease_epoch: 3,
    ...overrides,
  };
}

async function setup(graph: CanvasGetGraphResult, items: AttentionItem[] = []) {
  const calls: { method: string; params: unknown }[] = [];
  const rpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    switch (method) {
      case "workspace.list":
        return {
          workspaces: [{ workspace_id: "w1", name: "repo", root_path: "/w", is_git_repo: false, created_at_ms: 1, updated_at_ms: 1 }],
        };
      case "driver.list":
        return { drivers: [] };
      case "session.list":
        return { sessions: [] };
      case "pty.list":
        return { ptys: [] };
      case "attention.list":
        return { items };
      case "canvas.get_graph":
        return graph;
      case "canvas.save_layout":
        return { layout: { workspace_id: "w1", ...(params as object), updated_at_ms: 2 } };
      case "lease.revoke":
        if (revokeGate) await revokeGate;
        return {
          revoked: { ...revokedLease, lease_id: (params as { lease_id: string }).lease_id },
          new_fencing_epoch: 4,
          promoted_leases: [],
        };
      case "attention.resolve": {
        const { attention_id } = params as { attention_id: string };
        return { item: { ...items.find((i) => i.attention_id === attention_id)!, status: "resolved" } };
      }
      default:
        throw new Error(`unexpected rpc ${method}`);
    }
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "0.3", current_seq_id: 1 } });
  const settle = () =>
    act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  await settle();
  const onOpenInbox = vi.fn();
  const view = render(
    <CoreProvider value={{ store, connection: {} as DaemonConnection }}>
      <WorkflowCanvasView workspaceId="w1" onOpenInbox={onOpenInbox} />
    </CoreProvider>,
  );
  await settle();
  const saves = () => calls.filter((c) => c.method === "canvas.save_layout").map((c) => c.params);
  const resolves = () => calls.filter((c) => c.method === "attention.resolve").map((c) => c.params);
  return { store, view, calls, onOpenInbox, saves, resolves, settle };
}

const toneOf = (id: string) => screen.getByTestId(`node-${id}`).querySelector(".wf-node")!.getAttribute("data-tone");

describe("WorkflowCanvasView", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    unregisterCanvasNodeExtension("gate");
    localStorage.clear();
    resetAppearanceSettingsForTests();
  });

  it("ツールバーのドット背景トグルで Background の描画を切り替え、設定を永続化する", async () => {
    await setup({ workspace_id: "w1", nodes: [node("a")], edges: [] });
    const toggle = screen.getByRole("button", { name: "Canvas ドット背景" });
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByTestId("flow-background")).toBeTruthy();

    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    expect(screen.queryByTestId("flow-background")).toBeNull();
    expect(getAppearanceSettings().canvasDotGrid).toBe(false);
    expect(Object.values({ ...localStorage }).some((raw) => String(raw).includes('"canvasDotGrid":false'))).toBe(true);

    fireEvent.click(toggle);
    expect(screen.getByTestId("flow-background")).toBeTruthy();
  });

  it("Canvas に背景画像が設定されているときだけ data-has-custom-bg を付ける", async () => {
    const { view } = await setup({ workspace_id: "w1", nodes: [node("a")], edges: [] });
    const root = view.container.querySelector(".nx-canvas")!;
    expect(root.hasAttribute("data-has-custom-bg")).toBe(false);

    await act(async () => {
      await saveBackgroundImage("unified", new File(["png"], "bg.png", { type: "image/png" }));
    });
    // 背景モードが「なし」なら画像があっても透過しない。
    expect(root.hasAttribute("data-has-custom-bg")).toBe(false);
    act(() => setBackgroundMode("unified"));
    expect(root.getAttribute("data-has-custom-bg")).toBe("true");
    act(() => setBackgroundMode("per_view"));
    expect(root.hasAttribute("data-has-custom-bg")).toBe(false);
  });

  it("5 色の状態をノードへ投影し、標準 attribution を隠さず、未保存ノードを階層深さで自動配置する", async () => {
    await setup(
      {
        workspace_id: "w1",
        nodes: [
          node("run", { session_id: "s-run" }),
          node("att", { session_id: "s-att", tone: "attention" }),
          node("lease", { tone: "lease_wait" }),
          node("done", { tone: "done", session_status: "idle" }),
          node("err", { tone: "error", session_status: "error" }),
          node("stale", { session_id: "s-stale", tone: "attention", session_status: "idle" }),
        ],
        edges: [
          { edge_id: "e1", workspace_id: "w1", source_node_id: "run", target_node_id: "att", kind: "parent_child", created_at_ms: 1 },
          { edge_id: "e2", workspace_id: "w1", source_node_id: "att", target_node_id: "lease", kind: "stage_dependency", created_at_ms: 1 },
        ],
        layout: { workspace_id: "w1", positions: { run: { x: 500, y: 500 } }, updated_at_ms: 1 },
      },
      [attention("a1", "s-att")],
    );
    expect(["run", "att", "lease", "done", "err"].map(toneOf)).toEqual(["running", "attention", "lease-wait", "done", "error"]);
    // 要対応が解消済みなら attention 表示を残さない
    expect(toneOf("stale")).toBe("done");
    expect(flow.props.proOptions).toBeUndefined();
    const positions = Object.fromEntries(flow.props.nodes.map((n) => [n.id, n.position]));
    expect(positions).toMatchObject({ run: { x: 500, y: 500 }, att: { x: 0, y: 200 }, lease: { x: 0, y: 400 }, done: { x: 280, y: 0 } });
  });

  it("琥珀色ノード内の即答ボタンと選択中の y / n キーで attention.resolve を実行し、SecretInput は Inbox へ誘導する", async () => {
    const { resolves, onOpenInbox, settle } = await setup(
      {
        workspace_id: "w1",
        nodes: [node("n1", { session_id: "s1" }), node("n2", { session_id: "s2" }), node("n3", { session_id: "s3" })],
        edges: [],
      },
      [attention("a1", "s1"), attention("a2", "s2"), attention("a3", "s3", { kind: "secret_input" })],
    );
    const quick = screen.getByTestId("node-n1").querySelector(".wf-node-attention")!;
    expect(quick.classList.contains("nodrag")).toBe(true);
    expect(quick.classList.contains("nopan")).toBe(true);
    fireEvent.click(within(quick as HTMLElement).getByRole("button", { name: "常に承認" }));
    await settle();
    expect(resolves()).toEqual([{ attention_id: "a1", decision: { kind: "approve_always" } }]);
    expect(toneOf("n1")).toBe("running");

    act(() => flow.props.onNodesChange({ applyTo: (nodes) => nodes.map((n) => ({ ...n, selected: n.id === "n2" })) }));
    fireEvent.keyDown(window, { key: "n" });
    await settle();
    expect(resolves()[1]).toEqual({ attention_id: "a2", decision: { kind: "deny" } });

    fireEvent.click(within(screen.getByTestId("node-n3")).getByRole("button", { name: "Inbox でマスク入力" }));
    expect(onOpenInbox).toHaveBeenCalledWith("a3");
  });

  it("ノード移動・ビューポート変更を 400ms デバウンスして保存し、不正値とプログラム移動は送らず、アンマウント時にフラッシュする", async () => {
    const graph: CanvasGetGraphResult = { workspace_id: "w1", nodes: [node("n1")], edges: [] };
    const { saves, view } = await setup(graph);
    vi.useFakeTimers();

    act(() => flow.props.onNodesChange({ applyTo: (nodes) => nodes.map((n) => ({ ...n, position: { x: 10, y: 20 } })) }));
    act(() => flow.props.onNodeDragStop({}, { id: "n1" }));
    act(() => flow.props.onMoveEnd(null, { x: 1, y: 1, zoom: 1 }));
    act(() => vi.advanceTimersByTime(399));
    expect(saves()).toHaveLength(0);
    act(() => flow.props.onMoveEnd({}, { x: 3, y: 4, zoom: 0 }));
    act(() => vi.advanceTimersByTime(400));
    expect(saves()).toEqual([{ workspace_id: "w1", positions: { n1: { x: 10, y: 20 } } }]);

    act(() => flow.props.onMoveEnd({}, { x: 5, y: 6, zoom: 1.5 }));
    view.unmount();
    expect(saves()[1]).toEqual({ workspace_id: "w1", positions: { n1: { x: 10, y: 20 } }, viewport: { x: 5, y: 6, zoom: 1.5 } });

    // 削除済みワークスペースへはアンマウント時にも送らない
    vi.useRealTimers();
    const second = await setup(graph);
    act(() => flow.props.onNodeDragStop({}, { id: "n1" }));
    act(() => second.store.onEnvelope({ seq_id: 9, timestamp_ms: 9, event: { type: "workspace_deleted", workspace_id: "w1" } }));
    second.view.unmount();
    expect(second.saves()).toHaveLength(0);
  });

  it("canvas_layout_updated と再読込で届いたレイアウトを反映し、ドラッグ中のノードは表示中の位置を保つ", async () => {
    const graph: CanvasGetGraphResult = {
      workspace_id: "w1",
      nodes: [node("n1"), node("n2")],
      edges: [],
      layout: { workspace_id: "w1", positions: { n1: { x: 1, y: 1 }, n2: { x: 2, y: 2 } }, updated_at_ms: 1 },
    };
    const { store, settle } = await setup(graph);
    const position = (id: string) => flow.props.nodes.find((n) => n.id === id)!.position;
    act(() => flow.props.onNodeDragStart({}, { id: "n2" }));
    act(() =>
      store.onEnvelope({
        seq_id: 2,
        timestamp_ms: 2,
        event: {
          type: "canvas_layout_updated",
          layout: { workspace_id: "w1", positions: { n1: { x: 40, y: 41 }, n2: { x: 50, y: 51 } }, updated_at_ms: 2 },
        },
      }),
    );
    expect(position("n1")).toEqual({ x: 40, y: 41 });
    expect(position("n2")).toEqual({ x: 2, y: 2 });

    graph.layout = { workspace_id: "w1", positions: { n1: { x: 70, y: 71 } }, updated_at_ms: 3 };
    fireEvent.click(screen.getByRole("button", { name: "再読込" }));
    await settle();
    expect(position("n1")).toEqual({ x: 70, y: 71 });
  });

  it("選択肢のない自由記述の確認質問は Inbox の回答欄へ誘導する", async () => {
    const { onOpenInbox } = await setup(
      { workspace_id: "w1", nodes: [node("n1", { session_id: "s1" })], edges: [] },
      [attention("q1", "s1", { kind: "clarification_question" })],
    );
    fireEvent.click(within(screen.getByTestId("node-n1")).getByRole("button", { name: "Inbox で回答" }));
    expect(onOpenInbox).toHaveBeenCalledWith("q1");
  });

  it("ノードの未処理件数をセッションのライブな要対応件数へ追従させる", async () => {
    const { store } = await setup(
      { workspace_id: "w1", nodes: [node("n1", { session_id: "s1", pending_attention_count: 1 })], edges: [] },
      [attention("a1", "s1"), attention("a2", "s1")],
    );
    const status = () => screen.getByTestId("node-n1").querySelector(".wf-node-status")!.textContent;
    expect(status()).toContain("未処理 2 件");
    act(() => store.onEnvelope({ seq_id: 2, timestamp_ms: 2, event: { type: "attention_created", item: attention("a3", "s1") } }));
    expect(status()).toContain("未処理 3 件");
    act(() =>
      store.onEnvelope({
        seq_id: 3,
        timestamp_ms: 3,
        event: { type: "attention_updated", item: attention("a1", "s1", { status: "resolved" }) },
      }),
    );
    expect(status()).toContain("未処理 2 件");
  });

  it("フォーク境界 #4 に登録したカスタムノード型を nodeTypes へ合成して描画する", async () => {
    registerCanvasNodeExtension({
      nodeType: "gate",
      component: ({ node: n, tone }) => <span>{`gate:${n.title}:${tone}`}</span>,
    });
    await setup({ workspace_id: "w1", nodes: [node("g1", { node_type: "gate", tone: "done" }), node("s1")], edges: [] });
    expect(screen.getByTestId("node-g1").dataset.type).toBe("gate");
    expect(screen.getByText("gate:node g1:done")).toBeTruthy();
    expect(screen.getByTestId("node-s1").dataset.type).toBe("workflow");
  });

  it("LeaseWait ノードを紫トーンで描画し、待機順位を表示する", async () => {
    await setup({
      workspace_id: "w1",
      nodes: [node("q1", { tone: "lease_wait", lease_badge: badge({ state: "queued", queue_position: 1, lease_epoch: 0 }) })],
      edges: [],
    });
    expect(toneOf("q1")).toBe("lease-wait");
    expect(screen.getByTestId("node-q1").querySelector("[data-lease-wait]")!.textContent).toBe("待機 #1: deploy@gpu-01 [*]");
    expect(screen.getByTestId("node-q1").querySelector("[data-lease-badge]")).toBeNull();
  });

  it("保持中リースのノードにバッジと強制回収ボタンを出し、二重クリックせず回収後にグラフを取り直す", async () => {
    let release!: () => void;
    revokeGate = new Promise((resolve) => (release = resolve));
    const { settle, calls } = await setup({
      workspace_id: "w1",
      nodes: [node("h1", { lease_badge: badge() }), node("plain")],
      edges: [],
    });
    const holder = screen.getByTestId("node-h1");
    expect(holder.querySelector(".wf-lease-badge")!.textContent).toBe("deploy@gpu-01 · epoch 3");
    expect(screen.getByTestId("node-plain").querySelector("[data-lease-badge]")).toBeNull();
    expect(holder.querySelector(".wf-node-lease.nodrag.nopan")).toBeTruthy();

    flow.nodeEvents = [];
    const revoke = within(holder).getByRole("button", { name: "強制回収" });
    fireEvent.pointerDown(revoke);
    fireEvent.mouseDown(revoke);
    fireEvent.click(revoke);
    expect(flow.nodeEvents).toEqual([]);
    fireEvent.click(within(holder).getByRole("button", { name: "回収中…" }));
    release();
    await settle();
    revokeGate = null;
    expect(calls.filter((c) => c.method === "lease.revoke")).toEqual([{ method: "lease.revoke", params: { lease_id: "l1" } }]);
    expect(calls.filter((c) => c.method === "canvas.get_graph")).toHaveLength(2);
  });
});
