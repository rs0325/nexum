import "@xyflow/react/dist/style.css";
import "./workflow-canvas.css";
import type {
  AttentionDecision,
  AttentionItem,
  CanvasGetGraphResult,
  CanvasLayout,
  CanvasPosition,
  SessionSummary,
  WorkflowLeaseBadge,
  WorkflowNode,
  WorkflowNodeTone,
} from "@nexum/rpc-types";
import {
  Background,
  Controls,
  Handle,
  Position,
  ReactFlow,
  type Edge,
  type Node,
  type NodeChangeset,
  type NodeProps,
  type NodeTypes,
  type Viewport,
} from "@xyflow/react";
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ComponentType,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import { activeBackgroundSlot, setCanvasDotGrid, useAppearanceSettings } from "../appearance/appearanceStore";
import { AttentionQuickActions, isOneKeyBlocked, oneKeyDecision, oneKeyFromEvent, usesApproval } from "../components/attention";
import { Icon, ModelIcon } from "../components/icons";
import { formatDuration, useNow } from "../components/Sidebar";
import { useAction } from "../components/useAction";
import { compareAttention, useCore, useCoreState } from "../core-store";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { listCanvasNodeExtensions, type CanvasNodeExtensionProps } from "../extensions";
import { formatSessionModelEffort } from "../model-meta/modelMeta";
import { RevokeLeaseButton } from "../panels/remoteShared";
import { autoLayout } from "./canvasLayout";

const LAYOUT_SAVE_DEBOUNCE_MS = 400;
const TONES: WorkflowNodeTone[] = ["running", "attention", "lease_wait", "done", "error"];
/** `.wf-node` の幅。ワークスペース間の横オフセット計算に使う。 */
const NODE_WIDTH = 252;
const WORKSPACE_GAP = 120;

/**
 * Canvas の表示範囲。`workspace` は従来の単一ワークスペース表示で、レイアウト保存はこの範囲だけで行う。
 * `all` / `project` は複数ワークスペースのグラフを横に並べて結合する。
 */
export type CanvasScope = "all" | "session" | "project" | "workspace";

const SCOPES: { scope: CanvasScope; label: string }[] = [
  { scope: "all", label: "canvas.scopeAll" },
  { scope: "session", label: "canvas.scopeSession" },
  { scope: "project", label: "canvas.scopeProject" },
  { scope: "workspace", label: "canvas.scopeWorkspace" },
];

interface FlowNodeData extends Record<string, unknown> {
  node: WorkflowNode;
  workspaceId: string;
  /** 複数ワークスペースを結合表示するときだけ付けるワークスペース名。 */
  workspaceName?: string;
  session?: SessionSummary;
  tone: WorkflowNodeTone;
  attention?: AttentionItem;
  /** セッションの未解決要対応のライブ件数。セッションを持たないノードはデーモン提示値。 */
  pendingCount: number;
}

type FlowNode = Node<FlowNodeData>;

interface CanvasActions {
  decide: (item: AttentionItem, decision: AttentionDecision) => void;
  openInbox: (attentionId: string) => void;
  openSession?: (workspaceId: string, sessionId: string) => void;
  /** 強制回収後にリース表示を取り直す。 */
  reload: () => void;
  pending: boolean;
}

const CanvasActionsContext = createContext<CanvasActions | null>(null);
/** 全ノードの時間表示が共有する現在時刻。タイマーはビュー全体で 1 本にする。 */
const NowContext = createContext(0);

/** 表示対象のノード。`position` は保存済み → デーモン提示 → 自動配置（結合表示ではオフセット適用済み）。 */
interface CanvasEntry {
  id: string;
  workspaceId: string;
  node: WorkflowNode;
  position: CanvasPosition;
  saved?: CanvasPosition;
}

interface CanvasView {
  entries: CanvasEntry[];
  edges: Edge[];
  /** 複数ワークスペースを結合した表示。ノード ID をワークスペースで名前空間化する。 */
  multi: boolean;
}

/** `[data-tone]` の CSS 変数名へ合わせる。 */
function toneAttr(tone: WorkflowNodeTone): string {
  return tone === "lease_wait" ? "lease-wait" : tone;
}

/** 未解決の要対応があれば琥珀色、要対応が解消済みならセッションの最新状態からノードの状態色を決める。 */
function effectiveTone(node: WorkflowNode, session: SessionSummary | undefined, attention?: AttentionItem): WorkflowNodeTone {
  if (attention) return "attention";
  if (node.tone !== "attention") return node.tone;
  const status = session?.status ?? node.session_status;
  return status === "running" ? "running" : status === "error" ? "error" : "done";
}

function basePositions(graph: CanvasGetGraphResult): Record<string, CanvasPosition> {
  const auto = autoLayout(graph.nodes, graph.edges);
  return Object.fromEntries(
    graph.nodes.map((node) => [node.node_id, graph.layout?.positions[node.node_id] ?? node.position ?? auto[node.node_id]]),
  );
}

/** 起点セッション（と同じ `workflow_run_id` のセッション）のノードから、祖先と子孫をエッジ方向に沿って集める。 */
function sessionLineage(graph: CanvasGetGraphResult, sessions: Record<string, SessionSummary>, sessionId: string): Set<string> {
  const runId = sessions[sessionId]?.workflow_run_id;
  const seeds = graph.nodes
    .filter((n) => n.session_id === sessionId || (runId && n.session_id && sessions[n.session_id]?.workflow_run_id === runId))
    .map((n) => n.node_id);
  const result = new Set(seeds);
  for (const [from, to] of [
    ["source_node_id", "target_node_id"],
    ["target_node_id", "source_node_id"],
  ] as const) {
    const queue = [...seeds];
    const seen = new Set(seeds);
    while (queue.length > 0) {
      const current = queue.shift()!;
      for (const edge of graph.edges) {
        if (edge[from] !== current || seen.has(edge[to])) continue;
        seen.add(edge[to]);
        result.add(edge[to]);
        queue.push(edge[to]);
      }
    }
  }
  return result;
}

/** プロジェクトに属するセッションのノードと、それらへ直接つながるセッションを持たないノード（ステージ等）。 */
function projectNodes(graph: CanvasGetGraphResult, sessions: Record<string, SessionSummary>, projectId: string): Set<string> {
  const result = new Set(
    graph.nodes
      .filter((n) => n.session_id && sessions[n.session_id] && (sessions[n.session_id].project_id ?? "") === projectId)
      .map((n) => n.node_id),
  );
  const stages = new Set(graph.nodes.filter((n) => !n.session_id).map((n) => n.node_id));
  for (const edge of graph.edges) {
    if (result.has(edge.source_node_id) && stages.has(edge.target_node_id)) result.add(edge.target_node_id);
    if (result.has(edge.target_node_id) && stages.has(edge.source_node_id)) result.add(edge.source_node_id);
  }
  return result;
}

function toEdges(graph: CanvasGetGraphResult, include: Set<string>, prefix: string): Edge[] {
  return graph.edges
    .filter((edge) => include.has(edge.source_node_id) && include.has(edge.target_node_id))
    .map((edge) => ({
      id: prefix + edge.edge_id,
      source: prefix + edge.source_node_id,
      target: prefix + edge.target_node_id,
      label: edge.label,
      type: "smoothstep",
      className: `wf-edge wf-edge-${edge.kind}`,
    }));
}

/** ワークスペースごとのグラフを、互いに重ならないよう左から順に横へ並べて結合する。 */
function combineGraphs(parts: { workspaceId: string; graph: CanvasGetGraphResult; include: Set<string> }[]): CanvasView {
  const entries: CanvasEntry[] = [];
  const edges: Edge[] = [];
  let cursor = 0;
  for (const { workspaceId, graph, include } of parts) {
    const nodes = graph.nodes.filter((n) => include.has(n.node_id));
    if (nodes.length === 0) continue;
    const base = basePositions(graph);
    const xs = nodes.map((n) => base[n.node_id].x);
    const minX = Math.min(...xs);
    const minY = Math.min(...nodes.map((n) => base[n.node_id].y));
    const prefix = `${workspaceId}/`;
    for (const node of nodes) {
      const p = base[node.node_id];
      entries.push({ id: prefix + node.node_id, workspaceId, node, position: { x: p.x - minX + cursor, y: p.y - minY } });
    }
    edges.push(...toEdges(graph, include, prefix));
    cursor += Math.max(...xs) - minX + NODE_WIDTH + WORKSPACE_GAP;
  }
  return { entries, edges, multi: true };
}

function singleGraph(workspaceId: string, graph: CanvasGetGraphResult, include?: Set<string>): CanvasView {
  const auto = autoLayout(graph.nodes, graph.edges);
  const nodes = include ? graph.nodes.filter((n) => include.has(n.node_id)) : graph.nodes;
  return {
    entries: nodes.map((node) => {
      const saved = graph.layout?.positions[node.node_id];
      return { id: node.node_id, workspaceId, node, saved, position: saved ?? node.position ?? auto[node.node_id] };
    }),
    edges: toEdges(graph, new Set(nodes.map((n) => n.node_id)), ""),
    multi: false,
  };
}

function NodeAttention({ item }: { item: AttentionItem }) {
  const { t } = useTranslation();
  const actions = useContext(CanvasActionsContext)!;
  return (
    <div className="wf-node-attention nodrag nopan">
      <span className="wf-node-attention-title">{item.title}</span>
      {item.kind === "secret_input" ? (
        <button type="button" className="button attention-button" onClick={() => actions.openInbox(item.attention_id)}>
          {t("canvas.openSecretInInbox")}
        </button>
      ) : !usesApproval(item) && item.options.length === 0 ? (
        <button type="button" className="button attention-button" onClick={() => actions.openInbox(item.attention_id)}>
          {t("canvas.replyInInbox")}
        </button>
      ) : (
        <AttentionQuickActions item={item} pending={actions.pending} onDecide={(d) => actions.decide(item, d)} />
      )}
    </div>
  );
}

/** 待機中は待機順位、保持中は `os_user@target · epoch N` のバッジと強制回収ボタンを出す。 */
function NodeLease({ badge, tone }: { badge: WorkflowLeaseBadge; tone: WorkflowNodeTone }) {
  const { t } = useTranslation();
  const actions = useContext(CanvasActionsContext)!;
  const vars = { osUser: badge.os_user, target: badge.target_name, scope: badge.scope, epoch: badge.lease_epoch };
  if (tone === "lease_wait" || badge.state === "queued") {
    return (
      <span className="wf-node-lease-wait mono" data-lease-wait={badge.lease_id}>
        {t("leases.waitLabel", { ...vars, position: badge.queue_position ?? "?" })}
      </span>
    );
  }
  if (badge.state !== "active" && badge.state !== "grace_period") return null;
  return (
    <div className="wf-node-lease nodrag nopan" data-lease-badge={badge.lease_id}>
      <span className="wf-lease-badge mono" title={t(`leases.state.${badge.state}`)}>
        {t("leases.badge", vars)}
      </span>
      <RevokeLeaseButton leaseId={badge.lease_id} onRevoked={actions.reload} />
    </div>
  );
}

/** 稼働中は今回のターン開始からの稼働時間、それ以外は最終出力（なければ最終更新）からの経過時間。ホバーで正確な時刻。 */
function NodeTiming({ session }: { session: SessionSummary }) {
  const { t, i18n } = useTranslation();
  const now = useContext(NowContext);
  const running = session.status === "running";
  const at = running
    ? (session.last_turn_started_at_ms ?? session.updated_at_ms)
    : (session.last_output_at_ms ?? session.completed_at_ms ?? session.updated_at_ms);
  return (
    <span
      className="wf-node-timing mono"
      data-timing={running ? "running" : "last-output"}
      title={t("agent.lastOutputExact", { time: new Date(at).toLocaleString(i18n.resolvedLanguage) })}
    >
      {t(running ? "agent.workingFor" : "agent.lastOutput", { time: formatDuration(now - at) })}
    </span>
  );
}

function NodeFrame({ data, children }: { data: FlowNodeData; children: ReactNode }) {
  return (
    <div className="wf-node" data-tone={toneAttr(data.tone)} data-node-id={data.node.node_id}>
      <Handle type="target" position={Position.Top} isConnectable={false} />
      {children}
      {data.node.lease_badge && <NodeLease badge={data.node.lease_badge} tone={data.tone} />}
      {data.attention && <NodeAttention item={data.attention} />}
      <Handle type="source" position={Position.Bottom} isConnectable={false} />
    </div>
  );
}

function WorkflowNodeCard({ data }: NodeProps<FlowNode>) {
  const { t } = useTranslation();
  const actions = useContext(CanvasActionsContext)!;
  const { node, tone, pendingCount, session, workspaceId, workspaceName } = data;
  const sessionId = node.session_id;
  const openSession = actions.openSession;
  return (
    <NodeFrame data={data}>
      <div className="wf-node-header">
        <span className="tone-dot" data-tone={toneAttr(tone)} />
        <span className="wf-node-title">{node.title}</span>
        {sessionId && openSession && (
          <button
            type="button"
            className="button wf-node-open nodrag nopan"
            title={t("canvas.openSession")}
            onPointerDown={(e) => e.stopPropagation()}
            onMouseDown={(e) => e.stopPropagation()}
            onClick={(e) => {
              e.stopPropagation();
              openSession(workspaceId, sessionId);
            }}
          >
            <Icon name="chat" />
            {t("canvas.openSession")}
          </button>
        )}
      </div>
      {workspaceName && <span className="wf-node-workspace mono">{workspaceName}</span>}
      {node.subtitle && <span className="wf-node-sub mono">{node.subtitle}</span>}
      {session && (
        <span className="wf-node-model">
          <ModelIcon model={session.model_override} driverId={session.driver_id} size={14} />
          <span className="wf-node-model-label">
            {formatSessionModelEffort(session.model_override, session.reasoning_effort, session.driver_id)}
          </span>
        </span>
      )}
      <span className="wf-node-status">
        {t(`canvas.tone.${tone}`)}
        {pendingCount > 1 && ` · ${t("canvas.pendingCount", { count: pendingCount })}`}
      </span>
      {session && <NodeTiming session={session} />}
    </NodeFrame>
  );
}

const extensionNodes = new WeakMap<ComponentType<CanvasNodeExtensionProps>, ComponentType<NodeProps<FlowNode>>>();

/** 拡張ノードを状態色の枠と即答 UI で包む。同じ拡張には同一のコンポーネントを返す。 */
function extensionNode(Component: ComponentType<CanvasNodeExtensionProps>): ComponentType<NodeProps<FlowNode>> {
  let wrapped = extensionNodes.get(Component);
  if (!wrapped) {
    wrapped = ({ data, selected }: NodeProps<FlowNode>) => (
      <NodeFrame data={data}>
        <Component node={data.node} tone={data.tone} selected={selected} />
      </NodeFrame>
    );
    extensionNodes.set(Component, wrapped);
  }
  return wrapped;
}

function isFiniteViewport(viewport: Viewport): boolean {
  return Number.isFinite(viewport.x) && Number.isFinite(viewport.y) && Number.isFinite(viewport.zoom) && viewport.zoom > 0;
}

/**
 * セッション親子・ステージ依存を描画する Workflow Canvas。
 *
 * 表示範囲は全ワークスペース / 選択中セッションの系譜 / プロジェクト / 現在のワークスペースから切り替える。
 * 現在のワークスペース表示ではノード移動とビューポート変更をデバウンスして `canvas.save_layout` へ保存し、
 * 範囲切替・アンマウント時に未保存分を送る。
 * `Pending` の要対応を持つノードはノード内のボタン、または選択中の `y` / `n` キーで即答できる。
 *
 * @param activeSessionId `session` 範囲の起点と、`project` 範囲の既定プロジェクトに使う選択中セッション。
 * @param onOpenSession 指定時だけセッションノードに「開く」ボタンを出す。
 */
export default function WorkflowCanvasView({
  workspaceId,
  activeSessionId = null,
  onOpenInbox,
  onOpenSession,
}: {
  workspaceId: string;
  activeSessionId?: string | null;
  onOpenInbox: (attentionId: string) => void;
  onOpenSession?: (workspaceId: string, sessionId: string) => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const graphs = useCoreState((s) => s.canvasGraphs);
  const workspaces = useCoreState((s) => s.workspaces);
  const workspaceOrder = useCoreState((s) => s.workspaceOrder);
  const projects = useCoreState((s) => s.projects);
  const attentionItems = useCoreState((s) => s.attentionItems);
  const sessions = useCoreState((s) => s.sessions);
  const [scope, setScope] = useState<CanvasScope>("workspace");
  const [selectedProjectId, setSelectedProjectId] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [nodes, setNodes] = useState<FlowNode[]>([]);
  const appearance = useAppearanceSettings();
  const hasCustomBackground = activeBackgroundSlot(appearance, "canvas") !== null;
  const action = useAction();

  const activeSession = activeSessionId ? sessions[activeSessionId] : undefined;
  const projectId = selectedProjectId ?? activeSession?.project_id ?? "";

  const neededIds = useMemo(
    () =>
      scope === "workspace"
        ? [workspaceId]
        : scope === "session"
          ? activeSession
            ? [activeSession.workspace_id]
            : []
          : workspaceOrder,
    [scope, workspaceId, activeSession?.workspace_id, workspaceOrder],
  );

  const reload = useCallback(() => {
    setLoadError(null);
    Promise.all(neededIds.map((id) => store.loadCanvasGraph(id))).catch((err: unknown) =>
      setLoadError(formatUserErrorMessage(err)),
    );
  }, [store, neededIds]);

  useEffect(reload, [reload]);

  const view = useMemo<CanvasView | null>(() => {
    if (neededIds.some((id) => !graphs[id])) return null;
    switch (scope) {
      case "workspace":
        return singleGraph(workspaceId, graphs[workspaceId]);
      case "session":
        if (!activeSession) return null;
        return singleGraph(
          activeSession.workspace_id,
          graphs[activeSession.workspace_id],
          sessionLineage(graphs[activeSession.workspace_id], sessions, activeSession.session_id),
        );
      case "project":
        return combineGraphs(
          workspaceOrder.map((id) => ({ workspaceId: id, graph: graphs[id], include: projectNodes(graphs[id], sessions, projectId) })),
        );
      case "all":
        return combineGraphs(
          workspaceOrder.map((id) => ({ workspaceId: id, graph: graphs[id], include: new Set(graphs[id].nodes.map((n) => n.node_id)) })),
        );
    }
  }, [scope, neededIds, graphs, workspaceId, activeSession, sessions, workspaceOrder, projectId]);

  const nodeTypes = useMemo<NodeTypes>(
    () => ({
      workflow: WorkflowNodeCard,
      ...Object.fromEntries(listCanvasNodeExtensions().map((ext) => [ext.nodeType, extensionNode(ext.component)])),
    }),
    [],
  );

  const nodesRef = useRef(nodes);
  nodesRef.current = nodes;
  const viewportRef = useRef<Viewport | undefined>(undefined);
  const saveTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const appliedLayout = useRef<CanvasLayout | undefined>(undefined);
  const draggingIds = useRef(new Set<string>());
  const viewKey =
    scope === "session" ? `session|${activeSessionId ?? ""}` : scope === "project" ? `project|${projectId}` : scope;
  const appliedViewKey = useRef(viewKey);

  const pendingBySession = useMemo(() => {
    const map = new Map<string, AttentionItem[]>();
    for (const item of Object.values(attentionItems).sort(compareAttention)) {
      if (item.status !== "pending") continue;
      map.set(item.session_id, [...(map.get(item.session_id) ?? []), item]);
    }
    return map;
  }, [attentionItems]);

  useEffect(() => {
    if (!view) return;
    const layoutGraph = view.multi ? undefined : graphs[view.entries[0]?.workspaceId ?? workspaceId];
    if (scope === "workspace") viewportRef.current ??= layoutGraph?.layout?.viewport;
    // レイアウトが更新されたら（イベント・再読込）、ドラッグ中でも保存待ちでもないノードへ保存済み位置を反映する。
    const adoptLayout = layoutGraph?.layout !== appliedLayout.current && saveTimer.current === null;
    appliedLayout.current = layoutGraph?.layout;
    // 表示範囲が変わったら前の範囲の表示位置を引き継がない。
    const reset = appliedViewKey.current !== viewKey;
    appliedViewKey.current = viewKey;
    setNodes((previous) => {
      const byId = new Map(reset ? [] : previous.map((node) => [node.id, node]));
      return view.entries.map(({ id, workspaceId: ws, node, position, saved }): FlowNode => {
        const active = node.active_attention_id ? attentionItems[node.active_attention_id] : undefined;
        const attention =
          active?.status === "pending" ? active : node.session_id ? pendingBySession.get(node.session_id)?.[0] : undefined;
        const session = node.session_id ? sessions[node.session_id] : undefined;
        const prev = byId.get(id);
        // 結合表示は保存しないため、一度置いたノードは表示中の位置を保つ。
        const keepLocal =
          prev && (view.multi || !adoptLayout || !saved || prev.dragging || draggingIds.current.has(id));
        return {
          ...prev,
          id,
          type: Object.hasOwn(nodeTypes, node.node_type) ? node.node_type : "workflow",
          position: keepLocal ? prev.position : position,
          data: {
            node,
            workspaceId: ws,
            workspaceName: view.multi ? workspaces[ws]?.name : undefined,
            session,
            tone: effectiveTone(node, session, attention),
            attention,
            pendingCount: node.session_id
              ? (pendingBySession.get(node.session_id)?.length ?? 0)
              : node.pending_attention_count,
          },
        };
      });
    });
  }, [view, graphs, scope, viewKey, workspaceId, workspaces, attentionItems, pendingBySession, sessions, nodeTypes]);

  const visibleSessions = nodes.flatMap((n) => (n.data.session ? [n.data.session] : []));
  const now = useNow(
    visibleSessions.length === 0 ? null : visibleSessions.some((s) => s.status === "running") ? 1000 : 30_000,
  );

  const flushSave = useCallback(() => {
    saveTimer.current = null;
    if (!store.getState().workspaces[workspaceId] || nodesRef.current.length === 0) return;
    const positions = Object.fromEntries(nodesRef.current.map((node) => [node.id, node.position]));
    const viewport = viewportRef.current && isFiniteViewport(viewportRef.current) ? viewportRef.current : undefined;
    void store.saveCanvasLayout(workspaceId, positions, viewport).catch(() => {});
  }, [store, workspaceId]);

  const scheduleSave = useCallback(() => {
    if (saveTimer.current) clearTimeout(saveTimer.current);
    saveTimer.current = setTimeout(flushSave, LAYOUT_SAVE_DEBOUNCE_MS);
  }, [flushSave]);

  const flushPending = useCallback(() => {
    if (!saveTimer.current) return;
    clearTimeout(saveTimer.current);
    flushSave();
  }, [flushSave]);

  useEffect(() => flushPending, [flushPending]);

  const changeScope = (next: CanvasScope) => {
    flushPending();
    setScope(next);
  };

  const decide = (item: AttentionItem, decision: AttentionDecision) =>
    void action.run(() => store.resolveAttention(item.attention_id, decision));
  const actions: CanvasActions = { decide, openInbox: onOpenInbox, openSession: onOpenSession, reload, pending: action.pending };

  const selectedAttention = nodes.find((node) => node.selected)?.data.attention;
  useEffect(() => {
    if (!selectedAttention || action.pending) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (isOneKeyBlocked(event)) return;
      const key = oneKeyFromEvent(event);
      const decision = key && oneKeyDecision(selectedAttention, key, "yn");
      if (!decision) return;
      event.preventDefault();
      decide(selectedAttention, decision);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [selectedAttention, action.pending, decide]);

  const savedViewport = scope === "workspace" ? graphs[workspaceId]?.layout?.viewport : undefined;

  return (
    <div className="nx-canvas" data-has-custom-bg={hasCustomBackground ? "true" : undefined}>
      <header className="canvas-toolbar">
        <div className="canvas-scope">
          <div className="canvas-scope-segment" role="group" aria-label={t("canvas.scopeLabel")}>
            {SCOPES.map(({ scope: s, label }) => (
              <button
                key={s}
                type="button"
                className="canvas-scope-button"
                data-scope={s}
                aria-pressed={scope === s}
                onClick={() => changeScope(s)}
              >
                {t(label)}
              </button>
            ))}
          </div>
          {scope === "project" && (
            <select
              className="canvas-project-select"
              aria-label={t("canvas.projectFilter")}
              value={projectId}
              onChange={(e) => setSelectedProjectId(e.target.value)}
            >
              <option value="">{t("sidebar.noProject")}</option>
              {projects.map((p) => (
                <option key={p.project_id} value={p.project_id}>
                  {p.name}
                </option>
              ))}
            </select>
          )}
        </div>
        <ul className="canvas-legend" aria-label={t("canvas.legend")}>
          {TONES.map((tone) => (
            <li key={tone}>
              <span className="tone-dot" data-tone={toneAttr(tone)} />
              {t(`canvas.tone.${tone}`)}
            </li>
          ))}
        </ul>
        <div className="canvas-toolbar-actions">
          <button
            type="button"
            className="icon-button"
            aria-label={t("settings.canvasDots")}
            title={t("settings.canvasDots")}
            aria-pressed={appearance.canvasDotGrid}
            onClick={() => setCanvasDotGrid(!appearance.canvasDotGrid)}
          >
            <Icon name="dotsGrid" />
          </button>
          <button
            type="button"
            className="icon-button"
            aria-label={t("canvas.reload")}
            title={t("canvas.reload")}
            onClick={reload}
          >
            <Icon name="refresh" />
          </button>
        </div>
      </header>
      {action.error && (
        <p className="form-error" role="alert">
          {action.error}
        </p>
      )}
      {loadError ? (
        <div className="panel-placeholder" role="alert">
          <p>{t("canvas.loadFailed", { message: loadError })}</p>
        </div>
      ) : scope === "session" && !activeSession ? (
        <p className="panel-placeholder">{t("splitPane.emptyTitle")}</p>
      ) : !view ? (
        <p className="panel-placeholder">{t("canvas.loading")}</p>
      ) : view.entries.length === 0 ? (
        <div className="panel-placeholder">
          <h2>{t("canvas.emptyTitle")}</h2>
          <p className="muted">{t("canvas.emptyBody")}</p>
        </div>
      ) : (
        <CanvasActionsContext.Provider value={actions}>
          <NowContext.Provider value={now}>
            <ReactFlow<FlowNode>
              key={viewKey}
              className="nx-canvas-flow"
              nodes={nodes}
              edges={view.edges}
              nodeTypes={nodeTypes}
              nodesConnectable={false}
              deleteKeyCode={null}
              defaultViewport={savedViewport}
              fitView={!savedViewport}
              minZoom={0.2}
              maxZoom={2}
              onNodesChange={(changes: NodeChangeset<FlowNode>) => setNodes((current) => changes.applyTo(current))}
              onNodeDragStart={(_, node) => draggingIds.current.add(node.id)}
              onNodeDragStop={(_, node) => {
                draggingIds.current.delete(node.id);
                if (scope === "workspace") scheduleSave();
              }}
              onMoveEnd={(event, viewport) => {
                // fitView などプログラムからの移動（event が null）と、保存対象外の範囲の移動は保存しない。
                if (!event || scope !== "workspace") return;
                viewportRef.current = viewport;
                scheduleSave();
              }}
            >
              {appearance.canvasDotGrid && <Background />}
              <Controls showInteractive={false} />
            </ReactFlow>
          </NowContext.Provider>
        </CanvasActionsContext.Provider>
      )}
    </div>
  );
}
