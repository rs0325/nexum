import "@xyflow/react/dist/style.css";
import "./workflow-canvas.css";
import type {
  AttentionDecision,
  AttentionItem,
  CanvasLayout,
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
import { AttentionQuickActions, isOneKeyBlocked, oneKeyDecision, usesApproval } from "../components/attention";
import { Icon } from "../components/icons";
import { useAction } from "../components/useAction";
import { compareAttention, useCore, useCoreState } from "../core-store";
import { listCanvasNodeExtensions, type CanvasNodeExtensionProps } from "../extensions";
import { RevokeLeaseButton } from "../panels/remoteShared";
import { autoLayout } from "./canvasLayout";

const LAYOUT_SAVE_DEBOUNCE_MS = 400;
const TONES: WorkflowNodeTone[] = ["running", "attention", "lease_wait", "done", "error"];

interface FlowNodeData extends Record<string, unknown> {
  node: WorkflowNode;
  tone: WorkflowNodeTone;
  attention?: AttentionItem;
  /** セッションの未解決要対応のライブ件数。セッションを持たないノードはデーモン提示値。 */
  pendingCount: number;
}

type FlowNode = Node<FlowNodeData>;

interface CanvasActions {
  decide: (item: AttentionItem, decision: AttentionDecision) => void;
  openInbox: (attentionId: string) => void;
  /** 強制回収後にリース表示を取り直す。 */
  reload: () => void;
  pending: boolean;
}

const CanvasActionsContext = createContext<CanvasActions | null>(null);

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
  const { node, tone, pendingCount } = data;
  return (
    <NodeFrame data={data}>
      <div className="wf-node-header">
        <span className="tone-dot" data-tone={toneAttr(tone)} />
        <span className="wf-node-title">{node.title}</span>
      </div>
      {node.subtitle && <span className="wf-node-sub mono">{node.subtitle}</span>}
      <span className="wf-node-status">
        {t(`canvas.tone.${tone}`)}
        {pendingCount > 1 && ` · ${t("canvas.pendingCount", { count: pendingCount })}`}
      </span>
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
 * ワークスペースのセッション親子・ステージ依存を描画する Workflow Canvas。
 *
 * ノード移動とビューポート変更はデバウンスして `canvas.save_layout` へ保存し、アンマウント時に未保存分を送る。
 * `Pending` の要対応を持つノードはノード内のボタン、または選択中の `y` / `n` キーで即答できる。
 */
export default function WorkflowCanvasView({
  workspaceId,
  onOpenInbox,
}: {
  workspaceId: string;
  onOpenInbox: (attentionId: string) => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const graph = useCoreState((s) => s.canvasGraphs[workspaceId]);
  const attentionItems = useCoreState((s) => s.attentionItems);
  const sessions = useCoreState((s) => s.sessions);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [nodes, setNodes] = useState<FlowNode[]>([]);
  const appearance = useAppearanceSettings();
  const hasCustomBackground = activeBackgroundSlot(appearance, "canvas") !== null;
  const action = useAction();

  const reload = useCallback(() => {
    setLoadError(null);
    store.loadCanvasGraph(workspaceId).catch((err: unknown) => setLoadError(err instanceof Error ? err.message : String(err)));
  }, [store, workspaceId]);

  useEffect(reload, [reload]);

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

  const pendingBySession = useMemo(() => {
    const map = new Map<string, AttentionItem[]>();
    for (const item of Object.values(attentionItems).sort(compareAttention)) {
      if (item.status !== "pending") continue;
      map.set(item.session_id, [...(map.get(item.session_id) ?? []), item]);
    }
    return map;
  }, [attentionItems]);

  useEffect(() => {
    if (!graph) return;
    viewportRef.current ??= graph.layout?.viewport;
    const auto = autoLayout(graph.nodes, graph.edges);
    // レイアウトが更新されたら（イベント・再読込）、ドラッグ中でも保存待ちでもないノードへ保存済み位置を反映する。
    const adoptLayout = graph.layout !== appliedLayout.current && saveTimer.current === null;
    appliedLayout.current = graph.layout;
    setNodes((previous) => {
      const byId = new Map(previous.map((node) => [node.id, node]));
      return graph.nodes.map((node): FlowNode => {
        const active = node.active_attention_id ? attentionItems[node.active_attention_id] : undefined;
        const attention =
          active?.status === "pending" ? active : node.session_id ? pendingBySession.get(node.session_id)?.[0] : undefined;
        const prev = byId.get(node.node_id);
        const saved = graph.layout?.positions[node.node_id];
        const keepLocal = prev && (!adoptLayout || !saved || prev.dragging || draggingIds.current.has(node.node_id));
        return {
          ...prev,
          id: node.node_id,
          type: Object.hasOwn(nodeTypes, node.node_type) ? node.node_type : "workflow",
          // 反映対象外は表示中の位置を保ち、それ以外は保存済み → デーモン提示 → 自動配置の順に決める。
          position: keepLocal ? prev.position : (saved ?? node.position ?? auto[node.node_id]),
          data: {
            node,
            tone: effectiveTone(node, node.session_id ? sessions[node.session_id] : undefined, attention),
            attention,
            pendingCount: node.session_id
              ? (pendingBySession.get(node.session_id)?.length ?? 0)
              : node.pending_attention_count,
          },
        };
      });
    });
  }, [graph, attentionItems, pendingBySession, sessions, nodeTypes]);

  const edges = useMemo<Edge[]>(
    () =>
      (graph?.edges ?? []).map((edge) => ({
        id: edge.edge_id,
        source: edge.source_node_id,
        target: edge.target_node_id,
        label: edge.label,
        type: "smoothstep",
        className: `wf-edge wf-edge-${edge.kind}`,
      })),
    [graph],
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

  useEffect(
    () => () => {
      if (saveTimer.current) {
        clearTimeout(saveTimer.current);
        flushSave();
      }
    },
    [flushSave],
  );

  const decide = (item: AttentionItem, decision: AttentionDecision) =>
    void action.run(() => store.resolveAttention(item.attention_id, decision));
  const actions: CanvasActions = { decide, openInbox: onOpenInbox, reload, pending: action.pending };

  const selectedAttention = nodes.find((node) => node.selected)?.data.attention;
  useEffect(() => {
    if (!selectedAttention || action.pending) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (isOneKeyBlocked(event)) return;
      const decision = oneKeyDecision(selectedAttention, event.key, "yn");
      if (!decision) return;
      event.preventDefault();
      decide(selectedAttention, decision);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [selectedAttention, action.pending, decide]);

  return (
    <div className="nx-canvas" data-has-custom-bg={hasCustomBackground ? "true" : undefined}>
      <header className="canvas-toolbar">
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
        <p className="form-error mono" role="alert">
          {action.error}
        </p>
      )}
      {loadError ? (
        <div className="panel-placeholder" role="alert">
          <p className="mono">{t("canvas.loadFailed", { message: loadError })}</p>
        </div>
      ) : !graph ? (
        <p className="panel-placeholder">{t("canvas.loading")}</p>
      ) : graph.nodes.length === 0 ? (
        <div className="panel-placeholder">
          <h2>{t("canvas.emptyTitle")}</h2>
          <p className="muted">{t("canvas.emptyBody")}</p>
        </div>
      ) : (
        <CanvasActionsContext.Provider value={actions}>
          <ReactFlow<FlowNode>
            className="nx-canvas-flow"
            nodes={nodes}
            edges={edges}
            nodeTypes={nodeTypes}
            nodesConnectable={false}
            deleteKeyCode={null}
            defaultViewport={graph.layout?.viewport}
            fitView={!graph.layout?.viewport}
            minZoom={0.2}
            maxZoom={2}
            onNodesChange={(changes: NodeChangeset<FlowNode>) => setNodes((current) => changes.applyTo(current))}
            onNodeDragStart={(_, node) => draggingIds.current.add(node.id)}
            onNodeDragStop={(_, node) => {
              draggingIds.current.delete(node.id);
              scheduleSave();
            }}
            onMoveEnd={(event, viewport) => {
              // fitView などプログラムからの移動（event が null）は保存しない。
              if (!event) return;
              viewportRef.current = viewport;
              scheduleSave();
            }}
          >
            {appearance.canvasDotGrid && <Background />}
            <Controls showInteractive={false} />
          </ReactFlow>
        </CanvasActionsContext.Provider>
      )}
    </div>
  );
}
