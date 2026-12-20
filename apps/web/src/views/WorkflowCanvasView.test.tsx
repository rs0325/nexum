import type {
  AttentionItem,
  CanvasGetGraphResult,
  LeaseRecord,
  ProjectRecord,
  SessionSummary,
  WorkflowEdge,
  WorkflowLeaseBadge,
  WorkflowNode,
} from "@nexum/rpc-types";
import { readFileSync } from "node:fs";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import type { ComponentType, ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { saveBackgroundImage, setBackgroundMode } from "../appearance/appearanceActions";
import { getAppearanceSettings, resetAppearanceSettingsForTests } from "../appearance/appearanceStore";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import { DaemonRpcError } from "../daemon-client/http";
import { registerCanvasNodeExtension, unregisterCanvasNodeExtension } from "../extensions";
import "../i18n";
import { resetAllKeybinds, setKeybind } from "../keybindings/keybindStore";
import WorkflowCanvasView, { collectConnectedNodeIds } from "./WorkflowCanvasView";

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
  edges: { id: string; source: string; target: string; className: string }[];
  nodeTypes: Record<string, ComponentType<{ id: string; data: unknown; selected: boolean; type: string }>>;
  proOptions?: unknown;
  onNodesChange: (changes: { applyTo: (nodes: FlowNode[]) => FlowNode[] }) => void;
  onNodeDragStart: (event: unknown, node: { id: string; position?: { x: number; y: number } }, nodes?: FlowNode[]) => void;
  onNodeDrag: (event: unknown, node: { id: string; position: { x: number; y: number } }, nodes: FlowNode[]) => void;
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

function edge(id: string, source: string, target: string, workspaceId = "w1"): WorkflowEdge {
  return { edge_id: id, workspace_id: workspaceId, source_node_id: source, target_node_id: target, kind: "parent_child", created_at_ms: 1 };
}

function session(id: string, overrides: Partial<SessionSummary> = {}): SessionSummary {
  return {
    session_id: id,
    workspace_id: "w1",
    driver_id: "claude-cli",
    title: id,
    status: "idle",
    target: { kind: "local", working_dir: "/w" },
    sort_order: 0,
    project_sort_order: 0,
    created_at_ms: 1,
    updated_at_ms: 1,
    ...overrides,
  };
}

function project(id: string, name: string): ProjectRecord {
  return { project_id: id, name, sort_order: 0, is_collapsed: false, created_at_ms: 1, updated_at_ms: 1 };
}

interface SetupOptions {
  /** w1 以外のワークスペースのグラフ。ワークスペース一覧へも登録する。 */
  extraGraphs?: CanvasGetGraphResult[];
  sessions?: SessionSummary[];
  projects?: ProjectRecord[];
  activeSessionId?: string | null;
  onOpenSession?: (workspaceId: string, sessionId: string) => void;
  /** 指定時は `canvas.get_graph` をこの値で失敗させる。 */
  graphFailure?: unknown;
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

async function setup(graph: CanvasGetGraphResult, items: AttentionItem[] = [], options: SetupOptions = {}) {
  const graphs = [graph, ...(options.extraGraphs ?? [])];
  const calls: { method: string; params: unknown }[] = [];
  const rpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    switch (method) {
      case "workspace.list":
        return {
          workspaces: graphs.map((g, i) => ({
            workspace_id: g.workspace_id,
            name: i === 0 ? "repo" : `repo-${g.workspace_id}`,
            root_path: `/${g.workspace_id}`,
            is_git_repo: false,
            sort_order: i,
            is_collapsed: false,
            created_at_ms: 1,
            updated_at_ms: 1,
          })),
        };
      case "driver.list":
        return { drivers: [] };
      case "session.list":
        return { sessions: options.sessions ?? [] };
      case "project.list":
        return { projects: options.projects ?? [] };
      case "pty.list":
        return { ptys: [] };
      case "attention.list":
        return { items };
      case "canvas.get_graph":
        if (options.graphFailure) throw options.graphFailure;
        return graphs.find((g) => g.workspace_id === (params as { workspace_id: string }).workspace_id)!;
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
      <WorkflowCanvasView
        workspaceId="w1"
        activeSessionId={options.activeSessionId}
        onOpenInbox={onOpenInbox}
        onOpenSession={options.onOpenSession}
      />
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
    resetAllKeybinds();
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

  it("グラフ取得失敗は RPC コード・serde 診断・パスを出さず翻訳済みの文言だけを表示する", async () => {
    await setup({ workspace_id: "w1", nodes: [], edges: [] }, [], {
      graphFailure: new DaemonRpcError({
        code: "invalid_params",
        message: "missing field `workspace_id` at line 1 column 2 in /home/dev/.nexum/canvas.json",
        data: { field: "workspace_id" },
      }),
    });
    const alert = screen.getByRole("alert");
    expect(alert.textContent).toBe("ワークフローを取得できませんでした: 不正なパラメータ");
    expect(alert.textContent).not.toMatch(/invalid_params|missing field|home|workspace_id/);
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

  it("4 スコープ切替を表示し、既定はワークスペース、セッション範囲は未選択時に案内を出す", async () => {
    await setup({ workspace_id: "w1", nodes: [node("a")], edges: [] });
    const group = screen.getByRole("group", { name: "表示範囲" });
    const buttons = within(group).getAllByRole("button");
    expect(buttons.map((b) => b.textContent)).toEqual([
      "すべてのセッション",
      "このセッション内のみ",
      "このプロジェクト内のみ",
      "このワークスペース内のみ",
    ]);
    expect(buttons.map((b) => b.getAttribute("aria-pressed"))).toEqual(["false", "false", "false", "true"]);
    expect(screen.queryByRole("combobox", { name: "プロジェクト" })).toBeNull();

    fireEvent.click(within(group).getByRole("button", { name: "このセッション内のみ" }));
    expect(screen.getByText("表示するセッションを選択")).toBeTruthy();
    expect(screen.queryByTestId("flow")).toBeNull();
  });

  it("セッション範囲は選択セッションの祖先・子孫と同じ workflow_run_id のノードだけを表示し、レイアウトを保存しない", async () => {
    const { saves } = await setup(
      {
        workspace_id: "w1",
        nodes: [
          node("root", { session_id: "s-root" }),
          node("me", { session_id: "s-me" }),
          node("child", { session_id: "s-child" }),
          node("sibling", { session_id: "s-sibling" }),
          node("peer", { session_id: "s-peer" }),
          node("other", { session_id: "s-other" }),
        ],
        edges: [edge("e1", "root", "me"), edge("e2", "me", "child"), edge("e3", "root", "sibling")],
      },
      [],
      {
        sessions: [
          session("s-me", { workflow_run_id: "run-1" }),
          session("s-peer", { workflow_run_id: "run-1" }),
          session("s-root"),
          session("s-child"),
          session("s-sibling"),
          session("s-other"),
        ],
        activeSessionId: "s-me",
      },
    );
    fireEvent.click(screen.getByRole("button", { name: "このセッション内のみ" }));
    expect(flow.props.nodes.map((n) => n.id).sort()).toEqual(["child", "me", "peer", "root"]);
    expect(flow.props.edges.map((e) => e.id).sort()).toEqual(["e1", "e2"]);

    vi.useFakeTimers();
    act(() => flow.props.onNodeDragStop({}, { id: "me" }));
    act(() => flow.props.onMoveEnd({}, { x: 1, y: 1, zoom: 1 }));
    act(() => vi.advanceTimersByTime(1000));
    expect(saves()).toHaveLength(0);
  });

  it("すべての範囲は未取得のワークスペースを自動取得し、重ならないよう横へずらして結合表示する", async () => {
    const { calls } = await setup(
      {
        workspace_id: "w1",
        nodes: [node("a"), node("b")],
        edges: [edge("e1", "a", "b")],
        layout: { workspace_id: "w1", positions: { a: { x: 100, y: 50 }, b: { x: 400, y: 250 } }, updated_at_ms: 1 },
      },
      [],
      {
        extraGraphs: [
          {
            workspace_id: "w2",
            nodes: [node("a", { title: "w2 a" })],
            edges: [],
            layout: { workspace_id: "w2", positions: { a: { x: 0, y: 0 } }, updated_at_ms: 1 },
          },
        ],
      },
    );
    const graphCalls = () => calls.filter((c) => c.method === "canvas.get_graph").map((c) => c.params);
    expect(graphCalls()).toEqual([{ workspace_id: "w1" }]);

    fireEvent.click(screen.getByRole("button", { name: "すべてのセッション" }));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(graphCalls()).toContainEqual({ workspace_id: "w2" });
    const positions = Object.fromEntries(flow.props.nodes.map((n) => [n.id, n.position]));
    expect(positions).toEqual({
      "w1/a": { x: 0, y: 0 },
      "w1/b": { x: 300, y: 200 },
      // w1 の幅 300 + ノード幅 252 + 間隔 120
      "w2/a": { x: 672, y: 0 },
    });
    expect(flow.props.edges).toMatchObject([{ id: "w1/e1", source: "w1/a", target: "w1/b" }]);
    const badges = [...screen.getByTestId("flow").querySelectorAll(".wf-node-workspace")].map((el) => el.textContent);
    expect(badges).toEqual(["repo", "repo", "repo-w2"]);
  });

  it("プロジェクト範囲は選択セッションのプロジェクトを既定にし、全ワークスペース横断で所属セッションと関連ステージを表示する", async () => {
    await setup(
      {
        workspace_id: "w1",
        nodes: [node("p1", { session_id: "s1" }), node("stage"), node("free", { session_id: "s2" })],
        edges: [edge("e1", "p1", "stage")],
      },
      [],
      {
        extraGraphs: [{ workspace_id: "w2", nodes: [node("p2", { session_id: "s3" })], edges: [] }],
        sessions: [session("s1", { project_id: "pa" }), session("s2"), session("s3", { workspace_id: "w2", project_id: "pa" })],
        projects: [project("pa", "Alpha"), project("pb", "Beta")],
        activeSessionId: "s1",
      },
    );
    fireEvent.click(screen.getByRole("button", { name: "このプロジェクト内のみ" }));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const select = screen.getByRole("combobox", { name: "プロジェクト" }) as HTMLSelectElement;
    expect(select.value).toBe("pa");
    expect([...select.options].map((o) => o.textContent)).toEqual(["プロジェクトなし", "Alpha", "Beta"]);
    expect(flow.props.nodes.map((n) => n.id)).toEqual(["w1/p1", "w1/stage", "w2/p2"]);
    expect(flow.props.edges.map((e) => e.id)).toEqual(["w1/e1"]);

    fireEvent.change(select, { target: { value: "" } });
    expect(flow.props.nodes.map((n) => n.id)).toEqual(["w1/free"]);
    fireEvent.change(select, { target: { value: "pb" } });
    expect(screen.getByText("ワークフローはまだありません")).toBeTruthy();
  });

  it("セッションノードの「開く」ボタンはドラッグへ伝播せず onOpenSession を呼び、未指定時とセッションなしノードには出さない", async () => {
    const onOpenSession = vi.fn();
    await setup({ workspace_id: "w1", nodes: [node("n1", { session_id: "s1" }), node("stage")], edges: [] }, [], {
      onOpenSession,
    });
    const open = within(screen.getByTestId("node-n1")).getByRole("button", { name: "開く" });
    expect(open.classList.contains("nodrag")).toBe(true);
    expect(open.classList.contains("nopan")).toBe(true);
    flow.nodeEvents = [];
    fireEvent.pointerDown(open);
    fireEvent.mouseDown(open);
    fireEvent.click(open);
    expect(flow.nodeEvents).toEqual([]);
    expect(onOpenSession).toHaveBeenCalledWith("w1", "s1");
    expect(within(screen.getByTestId("node-stage")).queryByRole("button", { name: "開く" })).toBeNull();

    cleanup();
    await setup({ workspace_id: "w1", nodes: [node("n1", { session_id: "s1" })], edges: [] });
    expect(within(screen.getByTestId("node-n1")).queryByRole("button", { name: "開く" })).toBeNull();
  });

  it("ノードにモデルアイコンとモデル+Effort、稼働中は共有 1 秒タイマーの稼働時間、停止中は最終出力からの経過時間を出す", async () => {
    const start = new Date(2026, 0, 1, 12, 0, 0).getTime();
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    vi.setSystemTime(start);
    await setup(
      {
        workspace_id: "w1",
        nodes: [node("r1", { session_id: "s1" }), node("r2", { session_id: "s2" }), node("idle", { session_id: "s3" })],
        edges: [],
      },
      [],
      {
        sessions: [
          session("s1", { status: "running", model_override: "claude-opus-4-6", reasoning_effort: "high", last_turn_started_at_ms: start - 65_000 }),
          session("s2", { status: "running", driver_id: "acp:codex", last_turn_started_at_ms: start - 1_000 }),
          session("s3", { model_override: "gpt-5.4", last_output_at_ms: start - 125_000, updated_at_ms: start }),
        ],
      },
    );
    const card = (id: string) => screen.getByTestId(`node-${id}`);
    expect(card("r1").querySelector(".wf-node-model-label")!.textContent).toBe("Claude Opus 4.6 · High");
    expect(card("r1").querySelector("[data-model-brand]")!.getAttribute("data-model-brand")).toBe("anthropic");
    expect(card("r2").querySelector(".wf-node-model-label")!.textContent).toBe("Codex (ACP)");
    expect(card("idle").querySelector(".wf-node-model-label")!.textContent).toBe("GPT-5.4");

    const timing = (id: string) => card(id).querySelector(".wf-node-timing")!;
    expect(timing("r1").getAttribute("data-timing")).toBe("running");
    expect(timing("r1").textContent).toBe("実行中 01:05");
    expect(timing("idle").getAttribute("data-timing")).toBe("last-output");
    expect(timing("idle").textContent).toBe("最終出力 02:05前");
    expect(timing("idle").getAttribute("title")).toBe(
      `最終出力: ${new Date(start - 125_000).toLocaleString("ja")}`,
    );

    // 複数の稼働中ノードがあってもインターバルは 1 本だけ
    expect(vi.getTimerCount()).toBe(1);
    act(() => vi.advanceTimersByTime(2000));
    expect(timing("r1").textContent).toBe("実行中 01:07");
    expect(timing("r2").textContent).toBe("実行中 00:03");
  });

  it("接続エッジを標準 2.25px・選択時 3.25px の太線で描画する", async () => {
    await setup({ workspace_id: "w1", nodes: [node("a"), node("b")], edges: [edge("e1", "a", "b")] });
    // Vitest は CSS を読み込まないため、スタイルシートの宣言を直接確認する（apps/web 基準）。
    const canvasCss = readFileSync("src/views/workflow-canvas.css", "utf8");
    expect(flow.props.edges).toMatchObject([{ id: "e1", className: "wf-edge wf-edge-parent_child" }]);
    expect(canvasCss).toContain("--xy-edge-stroke-width: 2.25px;");
    expect(canvasCss).toContain("--xy-edge-stroke-width-selected: 3.25px;");
    expect(canvasCss).toMatch(/\.nx-canvas-flow \.react-flow__edge-path \{\s*stroke-width: 2\.25px;/);
    expect(canvasCss).toMatch(/\.react-flow__edge\.selected \.react-flow__edge-path[^{]*\{\s*stroke-width: 3\.25px;/);
  });

  describe("連結カードの一括ドラッグ", () => {
    const pointer = (init: Partial<Record<"ctrlKey" | "metaKey" | "altKey" | "shiftKey", boolean>> = {}) => ({
      ctrlKey: false,
      metaKey: false,
      altKey: false,
      shiftKey: false,
      ...init,
    });
    const groupGraph = (): CanvasGetGraphResult => ({
      workspace_id: "w1",
      nodes: [node("a"), node("b"), node("c"), node("solo")],
      edges: [edge("e1", "a", "b"), edge("e2", "c", "b")],
      layout: {
        workspace_id: "w1",
        positions: { a: { x: 0, y: 0 }, b: { x: 100, y: 0 }, c: { x: 200, y: 50 }, solo: { x: 500, y: 500 } },
        updated_at_ms: 1,
      },
    });
    const position = (id: string) => flow.props.nodes.find((n) => n.id === id)!.position;
    /** React Flow と同じく、ドラッグ中ノードの位置を onNodesChange で更新してから onNodeDrag を呼ぶ。 */
    const dragTo = (id: string, to: { x: number; y: number }, event = pointer()) => {
      act(() => flow.props.onNodesChange({ applyTo: (nodes) => nodes.map((n) => (n.id === id ? { ...n, position: to } : n)) }));
      act(() => flow.props.onNodeDrag(event, { id, position: to }, [flow.props.nodes.find((n) => n.id === id)!]));
    };
    const grouped = () =>
      [...document.querySelectorAll(".wf-node.is-group-dragging")].map((el) => el.getAttribute("data-node-id")).sort();

    it("collectConnectedNodeIds はエッジを無向として直接・間接の連結ノードを集め、循環でも停止する", () => {
      expect(collectConnectedNodeIds("x", [])).toEqual(new Set(["x"]));
      expect(collectConnectedNodeIds("c", [{ source: "a", target: "b" }, { source: "b", target: "c" }])).toEqual(
        new Set(["a", "b", "c"]),
      );
      expect(
        collectConnectedNodeIds("leaf", [
          { source: "root", target: "leaf" },
          { source: "root", target: "other" },
          { source: "other", target: "deep" },
          { source: "x", target: "y" },
        ]),
      ).toEqual(new Set(["root", "leaf", "other", "deep"]));
      expect(
        collectConnectedNodeIds("a", [
          { source: "a", target: "b" },
          { source: "b", target: "c" },
          { source: "c", target: "a" },
        ]),
      ).toEqual(new Set(["a", "b", "c"]));
    });

    it("Ctrl を押しながらのドラッグで連結カードを同じ差分だけ動かし、ドロップ後に全座標を保存する", async () => {
      const { saves } = await setup(groupGraph());
      expect(document.querySelector("[data-connected-drag-hint] kbd")!.textContent).toBe("Ctrl");
      vi.useFakeTimers();

      act(() => flow.props.onNodeDragStart(pointer({ ctrlKey: true }), { id: "a", position: { x: 0, y: 0 } }, []));
      dragTo("a", { x: 30, y: 40 }, pointer({ ctrlKey: true }));
      expect(position("b")).toEqual({ x: 130, y: 40 });
      expect(position("c")).toEqual({ x: 230, y: 90 });
      expect(position("solo")).toEqual({ x: 500, y: 500 });
      expect(grouped()).toEqual(["a", "b", "c"]);
      expect(screen.getByRole("status").textContent).toContain("連結カードを一括移動中");

      act(() => flow.props.onNodeDragStop(pointer({ ctrlKey: true }), { id: "a" }));
      expect(grouped()).toEqual([]);
      expect(screen.queryByRole("status")).toBeNull();
      act(() => vi.advanceTimersByTime(400));
      expect(saves()).toEqual([
        {
          workspace_id: "w1",
          positions: { a: { x: 30, y: 40 }, b: { x: 130, y: 40 }, c: { x: 230, y: 90 }, solo: { x: 500, y: 500 } },
        },
      ]);
    });

    it("修飾キーなしは単体移動、途中で押した時点から追従し、離すとその位置に残す", async () => {
      await setup(groupGraph());
      act(() => flow.props.onNodeDragStart(pointer(), { id: "b", position: { x: 100, y: 0 } }, []));
      dragTo("b", { x: 110, y: 0 });
      expect(position("a")).toEqual({ x: 0, y: 0 });
      expect(grouped()).toEqual([]);

      dragTo("b", { x: 120, y: 10 }, pointer({ ctrlKey: true }));
      expect(position("a")).toEqual({ x: 0, y: 0 });
      dragTo("b", { x: 125, y: 30 }, pointer({ ctrlKey: true }));
      expect(position("a")).toEqual({ x: 5, y: 20 });
      expect(position("c")).toEqual({ x: 205, y: 70 });

      dragTo("b", { x: 200, y: 200 });
      expect(position("a")).toEqual({ x: 5, y: 20 });
      expect(grouped()).toEqual([]);
      act(() => flow.props.onNodeDragStop(pointer(), { id: "b" }));
    });

    it("キーバインド変更に追従し、物理キーを含む割り当ては押下中のキーも要求する", async () => {
      act(() => setKeybind("canvas.dragConnected", "Alt+KeyG"));
      await setup(groupGraph());
      expect(document.querySelector("[data-connected-drag-hint] kbd")!.textContent).toBe("Alt+G");

      act(() => flow.props.onNodeDragStart(pointer({ altKey: true }), { id: "a", position: { x: 0, y: 0 } }, []));
      dragTo("a", { x: 10, y: 0 }, pointer({ altKey: true }));
      expect(position("b")).toEqual({ x: 100, y: 0 });

      fireEvent.keyDown(window, { code: "KeyG", key: "g", altKey: true });
      dragTo("a", { x: 20, y: 0 }, pointer({ altKey: true }));
      dragTo("a", { x: 25, y: 5 }, pointer({ altKey: true }));
      expect(position("b")).toEqual({ x: 105, y: 5 });

      fireEvent.keyUp(window, { code: "KeyG", key: "g" });
      dragTo("a", { x: 60, y: 5 }, pointer({ altKey: true }));
      expect(position("b")).toEqual({ x: 105, y: 5 });
      act(() => flow.props.onNodeDragStop(pointer(), { id: "a" }));
    });
  });
});
