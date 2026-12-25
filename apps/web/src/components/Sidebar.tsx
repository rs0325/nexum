import type {
  GlossaryScopeTarget,
  PeerGroupStatusResult,
  PeerMemberSummary,
  PeerMemberStatus,
  PeerSessionRecord,
  ProjectRecord,
  SessionSummary,
  WorkspaceRecord,
} from "@nexum/rpc-types";
import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type DragEvent,
  type FormEvent,
  type KeyboardEvent,
  type MouseEvent,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import { useCore, useCoreState, type CoreState, type SessionTimeline } from "../core-store";
import { formatUserErrorMessage } from "../errors/formatUserError";
import type { RemoteToolTab } from "../modals/RemoteToolsModal";
import {
  formatDriverFallbackName,
  resolveEffectiveSessionModelEffort,
} from "../model-meta/modelMeta";
import type { DockPanelRef } from "../views/dockTypes";
import { Collapsible } from "./Collapsible";
import type { ContextMenuItem } from "./ContextMenu";
import { Icon } from "./icons";
import { ModelIcon } from "./ModelIcon";
import { PathPickerInput } from "./PathPickerInput";
import { isBlockingPendingAttention, sessionTone, type SessionTone } from "./sessionTone";
import { useAction } from "./useAction";
import "./sidebar-v15.css";
import "./sidebar.css";

const SessionCreateModal = lazy(() => import("./SessionCreateModal"));
const ProjectManageModal = lazy(() => import("./ProjectManageModal"));
// 初期バンドルを抑えるため、メニューは初回オープン時に読み込む。
const ContextMenu = lazy(() => import("./ContextMenu").then((m) => ({ default: m.ContextMenu })));

type OpenPanel = (workspaceId: string, ref: DockPanelRef) => void;

export interface SidebarProps {
  onOpen: OpenPanel;
  /** 指定スコープの辞書を開く。未指定ならメニューに辞書項目を出さない。 */
  onOpenGlossary?: (target: GlossaryScopeTarget) => void;
  /** セッションを分割ペインで開く。未指定ならメニューに分割項目を出さない。 */
  onOpenSplit?: (workspaceId: string, sessionId: string, direction: "right" | "down") => void;
  /** リモートツールモーダルを指定タブで開く。未指定ならリース監視パネルを `onOpen` で Dock に開く。 */
  onOpenRemoteTool?: (tab: RemoteToolTab) => void;
  /** Dock のアクティブペインに表示中のセッション。 */
  activeSessionId?: string | null;
  /** Dock のいずれかのペインに表示中のセッション。 */
  openSessionIds?: readonly string[];
  /** 「ワークスペースなし」の新規セッション作成を要求する。未指定ならサイドバー内の作成モーダルを開く。 */
  onNewScratchSession?: () => void;
  /** PC グループの状態。`group` があるときだけ接続先 PC のセッションを専用セクションに表示する。 */
  peerGroup?: PeerGroupStatusResult | null;
  /** PC グループ設定を開く。未指定なら管理ボタンを出さない。 */
  onManagePeerGroup?: () => void;
  /** 指定した接続先 PC での新規セッション作成を要求する。未指定なら作成ボタンを出さない。 */
  onNewPeerSession?: (peerId: string) => void;
  /** 自端末のプロバイダー設定を開く。新規セッション作成モーダルのドライバー段階に設定ボタンを出す。 */
  onOpenProviderSettings?: () => void;
  /** ディレクトリが消失したワークスペースの再指定を開く。未指定ならメニューに再指定項目を出さない。 */
  onRebindWorkspace?: (workspaceId: string) => void;
}

export type DropPosition = "before" | "after" | "inside";

const DRAG_MIME = "application/x-nexum-sidebar";
const PEER_COLLAPSE_KEY = "nexum.sidebar.peerCollapsed";
const NO_PEER_SESSIONS: PeerSessionRecord[] = [];
const EMPTY_LEASE_WAIT_SESSIONS: ReadonlySet<string> = new Set();

function isLeaseWaitingTimeline(timeline: SessionTimeline | undefined): boolean {
  const items = timeline?.items;
  if (!items) return false;
  for (let i = items.length - 1; i >= 0; i--) {
    const item = items[i];
    if (item.type === "turn") {
      const turn = timeline.turns[item.turnId];
      return Boolean(turn?.running && turn.leases.length > 0);
    }
  }
  return false;
}

function sidebarSessionTone(session: SessionSummary, leaseWaiting: boolean, hasPendingAttention: boolean): SessionTone {
  if (session.status === "running" && leaseWaiting) return "lease-wait";
  return sessionTone(session, undefined, hasPendingAttention);
}

/** 稼働中セッションの経過時間だけを 1 秒ごとに再描画するリーフコンポーネント。 */
function RunningDuration({ startedAt }: { startedAt: number }) {
  const { t } = useTranslation();
  const now = useNow(1000);
  return (
    <span className="nx-sb-running">
      {t("sidebar.workingFor", { defaultValue: "作業中 {{time}}", time: formatDuration(now - startedAt) })}
    </span>
  );
}
const PEER_STATUS_LABELS: Record<PeerMemberStatus, string> = {
  online: "peerGroup.sidebarPeerOnline",
  connecting: "peerGroup.sidebarPeerConnecting",
  offline: "peerGroup.sidebarPeerOffline",
  revoked: "peerGroup.sidebarPeerRevoked",
};

/** PC グループ全体（`section`）と接続先 PC ごと（`peers`）の折りたたみ状態。 */
interface PeerCollapse {
  section: boolean;
  peers: string[];
}

function readPeerCollapse(): PeerCollapse {
  try {
    const value = JSON.parse(localStorage.getItem(PEER_COLLAPSE_KEY) ?? "null") as Partial<PeerCollapse> | null;
    return { section: value?.section === true, peers: Array.isArray(value?.peers) ? value.peers : [] };
  } catch {
    return { section: false, peers: [] };
  }
}

function writePeerCollapse(value: PeerCollapse) {
  try {
    localStorage.setItem(PEER_COLLAPSE_KEY, JSON.stringify(value));
  } catch {
    // 保存できない環境ではメモリ上の状態だけで動かす。
  }
}

/** プロジェクトのカラーパレット。色未指定のグループは名前のハッシュでここから選ぶ。 */
export const PROJECT_COLORS = ["#6366F1", "#0EA5E9", "#10B981", "#F59E0B", "#EF4444", "#EC4899", "#8B5CF6", "#14B8A6"];

function lastSegment(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

/** 名前から 2 文字のモノグラムを作る。区切りのある名前は先頭 2 語の頭文字を使う。 */
export function monogram(name: string): string {
  const words = name.split(/[\s\-_./\\]+/).filter(Boolean);
  const chars = words.length >= 2 ? [[...words[0]][0], [...words[1]][0]] : [...(words[0] ?? "")].slice(0, 2);
  return chars.join("").toUpperCase();
}

export function colorFor(key: string, explicit?: string): string {
  if (explicit) return explicit;
  let hash = 0;
  for (const char of key) hash = (hash * 31 + char.charCodeAt(0)) >>> 0;
  return PROJECT_COLORS[hash % PROJECT_COLORS.length];
}

export function Monogram({ name, color }: { name: string; color: string }) {
  return (
    <span className="nx-sb-mono" style={{ background: color }} title={name} aria-hidden="true">
      {monogram(name)}
    </span>
  );
}

/** 稼働時間を `mm:ss`（1 時間以上は `h:mm:ss`）で表す。 */
export function formatDuration(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const pad = (value: number) => String(value).padStart(2, "0");
  const hours = Math.floor(total / 3600);
  const rest = `${pad(Math.floor((total % 3600) / 60))}:${pad(total % 60)}`;
  return hours > 0 ? `${hours}:${rest}` : rest;
}

/** `ids` から `id` を取り出し、`targetId` の前（`after` なら後ろ）へ入れ直す。 */
export function moveId(ids: string[], id: string, targetId: string, after: boolean): string[] {
  const rest = ids.filter((x) => x !== id);
  const index = rest.indexOf(targetId);
  if (index < 0) return ids;
  rest.splice(after ? index + 1 : index, 0, id);
  return rest;
}

/** ポインタの縦位置が対象行の上半分なら `before`、下半分なら `after` を返す。 */
export function dropPosition(clientY: number, rect: { top: number; height: number }): "before" | "after" {
  return rect.height > 0 && clientY < rect.top + rect.height / 2 ? "before" : "after";
}

/** `intervalMs` ごとに現在時刻を更新する。`null` なら更新しない。 */
export function useNow(intervalMs: number | null): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    setNow(Date.now());
    if (intervalMs === null) return;
    const timer = setInterval(() => setNow(Date.now()), intervalMs);
    return () => clearInterval(timer);
  }, [intervalMs]);
  return now;
}

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="side-section">
      <header className="side-section-header">
        <h2>{title}</h2>
      </header>
      {children}
    </section>
  );
}

function FormError({ error }: { error: string | null }) {
  return error ? (
    <p className="form-error mono" role="alert">
      {error}
    </p>
  ) : null;
}

function WorkspaceAddForm({ onDone }: { onDone: () => void }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [path, setPath] = useState("");
  const [name, setName] = useState("");
  const action = useAction();

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const ok = await action.run(() =>
      store.createWorkspace({ root_path: path.trim(), ...(name.trim() ? { name: name.trim() } : {}) }),
    );
    if (ok) onDone();
  };

  return (
    <form className="side-form" onSubmit={submit}>
      <PathPickerInput
        label={t("workspaces.path")}
        mode="directory"
        required
        value={path}
        placeholder={t("workspaces.pathPlaceholder")}
        onChange={setPath}
      />
      <label>
        <span>
          {t("workspaces.name")} <span className="muted">({t("common.optional")})</span>
        </span>
        <input
          value={name}
          placeholder={path.trim() ? lastSegment(path.trim()) : t("workspaces.namePlaceholder")}
          onChange={(e) => setName(e.target.value)}
        />
      </label>
      <button type="submit" className="button primary" disabled={action.pending || !path.trim()}>
        {t("common.create")}
      </button>
      <FormError error={action.failure === null ? null : formatUserErrorMessage(action.failure)} />
    </form>
  );
}

/** Enter・フォーカス喪失で確定し、Escape で取り消すインライン名前編集。 */
function InlineRename({ value, onCommit, onCancel }: { value: string; onCommit: (next: string) => void; onCancel: () => void }) {
  const { t } = useTranslation();
  const done = useRef(false);
  const finish = (next: string | null) => {
    if (done.current) return;
    done.current = true;
    const trimmed = next?.trim();
    if (trimmed && trimmed !== value) onCommit(trimmed);
    else onCancel();
  };
  return (
    <input
      className="nx-sb-rename"
      aria-label={t("sidebar.rename")}
      defaultValue={value}
      autoFocus
      onClick={(e) => e.stopPropagation()}
      onDragStart={(e) => e.stopPropagation()}
      onKeyDown={(e) => {
        if (e.nativeEvent.isComposing || e.keyCode === 229) return;
        if (e.key === "Enter") finish(e.currentTarget.value);
        else if (e.key === "Escape") finish(null);
      }}
      onBlur={(e) => finish(e.currentTarget.value)}
    />
  );
}

/** 非稼働セッションの最終出力・更新からの経過時間ラベルを返す。 */
function useTimeLabels() {
  const { t, i18n } = useTranslation();
  return {
    elapsed: (ms: number) => {
      const minutes = Math.floor(ms / 60_000);
      if (minutes < 1) return t("sidebar.justNow", { defaultValue: "たった今" });
      if (minutes < 60) return t("sidebar.minutesAgo", { defaultValue: "{{count}}分", count: minutes });
      const hours = Math.floor(minutes / 60);
      if (hours < 24) return t("sidebar.hoursAgo", { defaultValue: "{{count}}時間", count: hours });
      return t("sidebar.daysAgo", { defaultValue: "{{count}}日", count: Math.floor(hours / 24) });
    },
    exact: (epochMs: number) => new Date(epochMs).toLocaleString(i18n.language),
  };
}

type StatusTab = "active" | "completed";
type DragItem = { kind: "workspace" | "project" | "session"; id: string; groupKey: string };
type DropState = { key: string; position: DropPosition } | null;
type Renaming = { kind: "workspace" | "session"; id: string } | null;
interface CreateRequest {
  /** `null` は「ワークスペースなし（Scratch）」を選択済み、`undefined` は未選択。 */
  workspaceId?: string | null;
  /** `null` は「プロジェクトなし」を選択済み、`undefined` は未選択。 */
  projectId?: string | null;
}
interface MenuState {
  x: number;
  y: number;
  items: ContextMenuItem[];
  label: string;
  anchor: HTMLElement | null;
}

interface SidebarGroup {
  key: string;
  kind: "workspace" | "project" | "none";
  id: string | null;
  name: string;
  color: string;
  collapsed: boolean;
  /** 全状態のセッションを並び順で保持する（並べ替え RPC 用）。 */
  orderedIds: string[];
  /** 検索・状態タブで絞り込んだ表示対象。 */
  visible: SessionSummary[];
  branch?: string;
  path?: string;
  scratch?: boolean;
  rootMissing?: boolean;
}

/** ワークスペース／プロジェクト別のグループ、横断検索、状態タブ、並べ替え、コンテキストメニューを備えた左サイドバー。 */
export function Sidebar({
  onOpen,
  onOpenGlossary,
  onOpenSplit,
  onOpenRemoteTool,
  activeSessionId,
  openSessionIds,
  onNewScratchSession,
  peerGroup,
  onManagePeerGroup,
  onNewPeerSession,
  onOpenProviderSettings,
  onRebindWorkspace,
}: SidebarProps) {
  const { t } = useTranslation();
  const { store, connection } = useCore();
  const workspaces = useCoreState((s) => s.workspaces);
  const workspaceOrder = useCoreState((s) => s.workspaceOrder);
  const activeId = useCoreState((s) => s.activeWorkspaceId);
  const projects = useCoreState((s) => s.projects);
  const sessionMap = useCoreState((s) => s.sessions);
  const selectLeaseWaitSessions = useMemo(() => {
    let lastTurns: Record<string, SessionTimeline> | null = null;
    let lastSet: ReadonlySet<string> = EMPTY_LEASE_WAIT_SESSIONS;
    return (state: CoreState): ReadonlySet<string> => {
      if (state.sessionTurns === lastTurns) return lastSet;
      lastTurns = state.sessionTurns;
      let next: Set<string> | null = null;
      for (const id in state.sessionTurns) {
        if (isLeaseWaitingTimeline(state.sessionTurns[id])) {
          (next ??= new Set()).add(id);
        }
      }
      if (!next) {
        lastSet = EMPTY_LEASE_WAIT_SESSIONS;
        return lastSet;
      }
      if (next.size === lastSet.size) {
        let same = true;
        for (const id of next) {
          if (!lastSet.has(id)) {
            same = false;
            break;
          }
        }
        if (same) return lastSet;
      }
      lastSet = next;
      return lastSet;
    };
  }, []);
  const leaseWaitSessions = useCoreState(selectLeaseWaitSessions);
  const attentionItems = useCoreState((s) => s.attentionItems);
  const drivers = useCoreState((s) => s.drivers);
  const peerDriversByPeer = useCoreState((s) => s.peerDriversByPeer);
  const peerProvidersByPeer = useCoreState((s) => s.peerProvidersByPeer);
  const worktreesByWorkspace = useCoreState((s) => s.worktreesByWorkspace);
  const groupMode = useCoreState((s) => s.sidebarGroupMode);
  const providerConnections = useCoreState((s) => s.providerConnections);
  const [query, setQuery] = useState("");
  const [tab, setTab] = useState<StatusTab>("active");
  const [addingWorkspace, setAddingWorkspace] = useState(false);
  const [noneCollapsed, setNoneCollapsed] = useState(false);
  const [creating, setCreating] = useState<CreateRequest | null>(null);
  const [editingProject, setEditingProject] = useState<ProjectRecord | "new" | null>(null);
  const [menu, setMenu] = useState<MenuState | null>(null);
  const [renaming, setRenaming] = useState<Renaming>(null);
  const [drop, setDrop] = useState<DropState>(null);
  const drag = useRef<DragItem | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [restartingIds, setRestartingIds] = useState<ReadonlySet<string>>(() => new Set());
  const [peerCollapse, setPeerCollapse] = useState(readPeerCollapse);
  const labels = useTimeLabels();

  const sessions = useMemo(() => Object.values(sessionMap), [sessionMap]);
  const peerMembers = useMemo(
    () =>
      peerGroup?.group
        ? peerGroup.members.filter((m) => !m.is_self && m.status !== "revoked" && m.role !== "viewer" && !m.client_only)
        : [],
    [peerGroup],
  );
  const activePeerIds = useMemo(() => new Set(peerMembers.map((m) => m.peer_id)), [peerMembers]);
  const peerSessions = useMemo(
    () => (peerGroup?.group ? peerGroup.peer_sessions.filter((r) => activePeerIds.has(r.peer_id)) : NO_PEER_SESSIONS),
    [peerGroup, activePeerIds],
  );
  const blockingAttentionSessions = useMemo(() => {
    const set = new Set<string>();
    for (const item of Object.values(attentionItems)) {
      if (isBlockingPendingAttention(item)) set.add(item.session_id);
    }
    for (const { item } of peerGroup?.peer_attentions ?? []) {
      if (isBlockingPendingAttention(item)) set.add(item.session_id);
    }
    return set;
  }, [attentionItems, peerGroup]);
  const hasIdle =
    sessions.some((s) => s.status !== "running") || peerSessions.some((r) => r.session.status !== "running");
  const now = useNow(hasIdle ? 30_000 : null);
  const closeMenu = useCallback(() => setMenu(null), []);
  const closeProjectModal = useCallback(() => setEditingProject(null), []);

  /** Scratch ワークスペースは一時パス由来の名前を出さず、固定の表示名にする。 */
  const workspaceName = (workspace: WorkspaceRecord) => (workspace.is_scratch ? t("sidebar.noWorkspace") : workspace.name);

  const projectById = useMemo(() => new Map(projects.map((p) => [p.project_id, p])), [projects]);
  const driverNames = useMemo(() => new Map(drivers.map((d) => [d.driver_id, d.display_name])), [drivers]);
  const resolveDriverName = (driverId: string, peerId?: string) =>
    (peerId ? peerDriversByPeer[peerId]?.find((d) => d.driver_id === driverId)?.display_name : undefined) ??
    driverNames.get(driverId) ??
    formatDriverFallbackName(driverId);
  /** 一覧行の表示・ツールチップ・アイコン判定用に、実際に適用されるモデルと推論レベルを解決する。 */
  const sessionModelMeta = (
    session: { driver_id: string; model_override?: string | null; reasoning_effort?: string | null },
    peerId?: string,
  ) => {
    const driver = resolveDriverName(session.driver_id, peerId);
    // ピアのセッションは接続先 PC から同期されたプロバイダー設定で既定値を解決する（未同期・旧版ピアは空配列）。
    const effective = resolveEffectiveSessionModelEffort({
      driverId: session.driver_id,
      modelOverride: session.model_override,
      reasoningEffort: session.reasoning_effort,
      providerConnections: peerId ? (peerProvidersByPeer[peerId] ?? []) : providerConnections,
      driverDefaultFallbackLabel: driver,
    });
    const effortText = effective.isDefaultEffort ? effective.defaultEffortLabel : effective.effortLabel;
    const modelTitle = !effective.effectiveModelId
      ? t("agent.driverDefaultModel", { driver })
      : effective.isDefaultModel
        ? t("agent.resolvedDefault", { value: effective.modelDisplayName })
        : effective.modelDisplayName;
    const effortTitle =
      effective.isDefaultEffort && effective.defaultEffortLabel
        ? t("agent.resolvedDefault", { value: effective.effortLabel })
        : effective.effortLabel;
    return {
      label: effortText ? `${effective.modelDisplayName} · ${effortText}` : effective.modelDisplayName,
      title: `${driver} · ${modelTitle} · ${effortTitle}`,
      modelId: effective.effectiveModelId ?? undefined,
    };
  };
  const pendingBySession = useMemo(() => {
    const counts = new Map<string, number>();
    for (const item of Object.values(attentionItems)) {
      if (item.status === "pending") counts.set(item.session_id, (counts.get(item.session_id) ?? 0) + 1);
    }
    return counts;
  }, [attentionItems]);

  const branchOf = (session: SessionSummary): string | undefined => {
    if (!session.worktree_path) return undefined;
    const worktree = worktreesByWorkspace[session.workspace_id]?.find((w) => w.path === session.worktree_path);
    return worktree?.branch ?? lastSegment(session.worktree_path);
  };

  const tokens = useMemo(() => query.trim().toLowerCase().split(/\s+/).filter(Boolean), [query]);
  const matched = useMemo(() => {
    if (tokens.length === 0) return sessions;
    return sessions.filter((session) => {
      const haystack = [
        session.title,
        branchOf(session),
        session.worktree_path,
        driverNames.get(session.driver_id),
        session.driver_id,
        session.harness_name,
        session.model_override,
        workspaces[session.workspace_id] && workspaceName(workspaces[session.workspace_id]),
        session.project_id ? projectById.get(session.project_id)?.name : undefined,
      ]
        .filter(Boolean)
        .join("\n")
        .toLowerCase();
      return tokens.every((token) => haystack.includes(token));
    });
  }, [sessions, tokens, driverNames, workspaces, projectById, worktreesByWorkspace]);

  const peerWorkspaceNames = useMemo(
    () =>
      new Map(
        (peerGroup?.peer_workspaces ?? [])
          .filter((r) => activePeerIds.has(r.peer_id))
          .map((r) => [`${r.peer_id}:${r.workspace.workspace_id}`, r.workspace.is_scratch ? t("sidebar.noWorkspace") : r.workspace.name]),
      ),
    [peerGroup, activePeerIds, t],
  );
  const peerMatched = useMemo(() => {
    if (tokens.length === 0) return peerSessions;
    return peerSessions.filter(({ peer_id, peer_name, session }) => {
      const haystack = [
        session.title,
        peer_name,
        peerWorkspaceNames.get(`${peer_id}:${session.workspace_id}`),
        driverNames.get(session.driver_id),
        session.driver_id,
        session.harness_name,
        session.model_override,
      ]
        .filter(Boolean)
        .join("\n")
        .toLowerCase();
      return tokens.every((token) => haystack.includes(token));
    });
  }, [peerSessions, tokens, peerWorkspaceNames, driverNames]);

  const counts = useMemo(() => {
    const all = [...matched, ...peerMatched.map((r) => r.session)];
    const completed = all.filter((s) => s.completed_at_ms !== undefined).length;
    return { active: all.length - completed, completed };
  }, [matched, peerMatched]);
  const visibleIds = useMemo(
    () => new Set(matched.filter((s) => (s.completed_at_ms !== undefined) === (tab === "completed")).map((s) => s.session_id)),
    [matched, tab],
  );

  const groups = useMemo<SidebarGroup[]>(() => {
    const byOrder = (key: "sort_order" | "project_sort_order") => (a: SessionSummary, b: SessionSummary) =>
      a[key] - b[key] || b.updated_at_ms - a.updated_at_ms;
    const build = (
      base: Omit<SidebarGroup, "orderedIds" | "visible">,
      members: SessionSummary[],
      key: "sort_order" | "project_sort_order",
    ): SidebarGroup => {
      const ordered = [...members].sort(byOrder(key));
      return {
        ...base,
        orderedIds: ordered.map((s) => s.session_id),
        visible: ordered.filter((s) => visibleIds.has(s.session_id)),
      };
    };
    if (groupMode === "workspace") {
      return workspaceOrder.map((id) => {
        const workspace = workspaces[id];
        const scratch = workspace.is_scratch === true;
        return build(
          {
            key: `ws:${id}`,
            kind: "workspace",
            id,
            name: workspaceName(workspace),
            color: scratch ? "var(--nx-text-muted)" : colorFor(id),
            collapsed: workspace.is_collapsed,
            ...(scratch
              ? { scratch }
              : {
                  branch: worktreesByWorkspace[id]?.find((w) => w.is_main)?.branch,
                  path: workspace.root_path,
                  rootMissing: workspace.root_missing === true,
                }),
          },
          sessions.filter((s) => s.workspace_id === id),
          "sort_order",
        );
      });
    }
    return [
      ...projects.map((project) =>
        build(
          {
            key: `project:${project.project_id}`,
            kind: "project",
            id: project.project_id,
            name: project.name,
            color: colorFor(project.project_id, project.color),
            collapsed: project.is_collapsed,
          },
          sessions.filter((s) => s.project_id === project.project_id),
          "project_sort_order",
        ),
      ),
      build(
        {
          key: "project:none",
          kind: "none",
          id: null,
          name: t("sidebar.noProject"),
          color: "var(--nx-text-muted)",
          collapsed: noneCollapsed,
        },
        sessions.filter((s) => !s.project_id || !projectById.has(s.project_id)),
        "project_sort_order",
      ),
    ];
  }, [groupMode, workspaceOrder, workspaces, worktreesByWorkspace, sessions, projects, projectById, visibleIds, noneCollapsed, t]);

  const searching = tokens.length > 0;
  const shownGroups = searching ? groups.filter((g) => g.visible.length > 0) : groups;

  const openSession = (session: SessionSummary) => {
    if (session.workspace_id !== activeId) store.setActiveWorkspace(session.workspace_id);
    onOpen(session.workspace_id, { kind: "session", sessionId: session.session_id });
  };

  /** 連続操作を取りこぼさないよう、操作ごとに独立して実行し直近の失敗だけを表示する。 */
  const run = (task: () => Promise<unknown>) => {
    setError(null);
    task().catch((err: unknown) => setError(formatUserErrorMessage(err)));
  };

  const reorderGroupSessions = (group: SidebarGroup, sessionIds: string[]) =>
    store.reorderSessions(
      group.kind === "workspace"
        ? { scope: "workspace", workspace_id: group.id ?? undefined, session_ids: sessionIds }
        : { scope: "project", ...(group.id ? { project_id: group.id } : {}), session_ids: sessionIds },
    );

  const moveSessionToProject = (session: SessionSummary, projectId: string | null) =>
    store.updateSession({
      session_id: session.session_id,
      update_project: true,
      ...(projectId ? { project_id: projectId } : {}),
      update_model: false,
      update_reasoning_effort: false,
    });

  const toggleCollapse = (group: SidebarGroup) => {
    if (group.kind === "none") setNoneCollapsed(!group.collapsed);
    else if (group.kind === "workspace") run(() => store.updateWorkspace({ workspace_id: group.id!, is_collapsed: !group.collapsed }));
    else
      run(() =>
        store.updateProject({
          project_id: group.id!,
          is_collapsed: !group.collapsed,
          update_color: false,
          update_description: false,
        }),
      );
  };

  const groupIds = (kind: "workspace" | "project") =>
    kind === "workspace" ? workspaceOrder : projects.map((p) => p.project_id);

  const reorderGroups = (kind: "workspace" | "project", ids: string[]) =>
    kind === "workspace" ? store.reorderWorkspaces(ids) : store.reorderProjects(ids);

  const shiftGroup = (group: SidebarGroup, delta: -1 | 1) => {
    if (group.kind === "none") return;
    const ids = groupIds(group.kind);
    const target = ids[ids.indexOf(group.id!) + delta];
    if (target) run(() => reorderGroups(group.kind as "workspace" | "project", moveId(ids, group.id!, target, delta > 0)));
  };

  const shiftSession = (group: SidebarGroup, session: SessionSummary, delta: -1 | 1) => {
    const index = group.visible.findIndex((s) => s.session_id === session.session_id);
    const target = group.visible[index + delta];
    if (target) {
      run(() => reorderGroupSessions(group, moveId(group.orderedIds, session.session_id, target.session_id, delta > 0)));
    }
  };

  const openMenu = (event: MouseEvent<HTMLElement>, label: string, items: ContextMenuItem[]) => {
    event.preventDefault();
    event.stopPropagation();
    const anchor = event.currentTarget;
    if (event.type === "contextmenu") {
      setMenu({ x: event.clientX, y: event.clientY, items, label, anchor });
    } else {
      const rect = anchor.getBoundingClientRect();
      setMenu({ x: rect.left, y: rect.bottom, items, label, anchor });
    }
  };

  const glossaryItem = (target: GlossaryScopeTarget): ContextMenuItem[] =>
    onOpenGlossary ? [{ id: "glossary", label: t("sidebar.openGlossary"), icon: "book", onSelect: () => onOpenGlossary(target) }] : [];

  const groupMenu = (group: SidebarGroup): ContextMenuItem[] => {
    const ids = group.kind === "none" ? [] : groupIds(group.kind);
    const index = group.id ? ids.indexOf(group.id) : -1;
    const common: ContextMenuItem[] = [
      { id: "new-session", label: t("sidebar.newSession"), icon: "plus", onSelect: () => setCreating(createRequestFor(group)) },
    ];
    const order: ContextMenuItem[] =
      group.kind === "none"
        ? []
        : [
            { id: "up", label: t("sidebar.moveUp"), icon: "chevronUp", disabled: index <= 0, onSelect: () => shiftGroup(group, -1) },
            {
              id: "down",
              label: t("sidebar.moveDown"),
              icon: "chevronDown",
              disabled: index < 0 || index >= ids.length - 1,
              onSelect: () => shiftGroup(group, 1),
            },
          ];
    const collapse: ContextMenuItem = {
      id: "collapse",
      label: group.collapsed ? t("sidebar.expand") : t("sidebar.collapse"),
      icon: group.collapsed ? "chevronDown" : "chevronUp",
      onSelect: () => toggleCollapse(group),
    };
    if (group.kind === "workspace") {
      const workspace = workspaces[group.id!];
      if (group.scratch) return [...common, ...order, collapse];
      const rebind: ContextMenuItem[] =
        group.rootMissing && onRebindWorkspace
          ? [
              {
                id: "rebind",
                label: t("workspaceMissing.rebindMenuItem"),
                icon: "folderOpen",
                onSelect: () => onRebindWorkspace(group.id!),
              },
            ]
          : [];
      return [
        ...common,
        { id: "rename", label: t("sidebar.rename"), icon: "edit", onSelect: () => setRenaming({ kind: "workspace", id: group.id! }) },
        ...rebind,
        ...order,
        collapse,
        ...glossaryItem({ scope: "workspace", workspace_id: group.id! }),
        { id: "copy-path", label: t("sidebar.copyPath"), icon: "copy", onSelect: () => void navigator.clipboard?.writeText(workspace.root_path) },
        { type: "separator" },
        { id: "delete", label: t("sidebar.deleteWorkspace"), icon: "trash", danger: true, onSelect: () => removeWorkspace(workspace) },
      ];
    }
    if (group.kind === "project") {
      const project = projectById.get(group.id!)!;
      return [
        ...common,
        { id: "edit", label: t("projects.editTitle"), icon: "edit", onSelect: () => setEditingProject(project) },
        ...order,
        collapse,
        ...glossaryItem({ scope: "project", project_id: project.project_id }),
        { type: "separator" },
        { id: "delete", label: t("sidebar.deleteProject"), icon: "trash", danger: true, onSelect: () => removeProject(project) },
      ];
    }
    return [...common, collapse];
  };

  const splitItems = (session: SessionSummary): ContextMenuItem[] =>
    onOpenSplit
      ? [
          {
            id: "split-right",
            label: t("sidebar.openSplitRight"),
            icon: "sidebarRight",
            onSelect: () => onOpenSplit(session.workspace_id, session.session_id, "right"),
          },
          {
            id: "split-down",
            label: t("sidebar.openSplitDown"),
            icon: "chevronDown",
            onSelect: () => onOpenSplit(session.workspace_id, session.session_id, "down"),
          },
        ]
      : [];

  const completedItem = (session: SessionSummary): ContextMenuItem => {
    const completed = session.completed_at_ms !== undefined;
    return {
      id: "completed",
      label: completed ? t("sidebar.restoreActive") : t("sidebar.markCompleted"),
      icon: completed ? "refresh" : "checkCircle",
      onSelect: () => run(() => store.setSessionCompleted(session.session_id, !completed)),
    };
  };

  const restartSession = (session: SessionSummary) => {
    if (restartingIds.has(session.session_id)) return;
    const tone = sidebarSessionTone(
      session,
      leaseWaitSessions.has(session.session_id),
      blockingAttentionSessions.has(session.session_id),
    );
    const needsConfirm =
      tone === "running" ||
      tone === "attention" ||
      tone === "lease-wait" ||
      session.status === "running";
    if (needsConfirm && !window.confirm(t("sidebar.restartRunningConfirm", { name: session.title }))) return;
    setError(null);
    setRestartingIds((prev) => {
      const next = new Set(prev);
      next.add(session.session_id);
      return next;
    });
    void connection
      .callRpc("session.restart", { session_id: session.session_id })
      .catch((err: unknown) => setError(formatUserErrorMessage(err)))
      .finally(() => {
        setRestartingIds((prev) => {
          if (!prev.has(session.session_id)) return prev;
          const next = new Set(prev);
          next.delete(session.session_id);
          return next;
        });
      });
  };

  const restartItems = (session: SessionSummary): ContextMenuItem[] => {
    if (session.driver_id.startsWith("import:")) return [];
    const restarting = restartingIds.has(session.session_id);
    return [
      {
        id: "restart",
        label: restarting ? t("sidebar.restartingRuntime") : t("sidebar.restartRuntime"),
        icon: "refresh",
        disabled: restarting,
        onSelect: () => restartSession(session),
      },
    ];
  };

  const stopItems = (session: SessionSummary): ContextMenuItem[] =>
    session.status === "running"
      ? [{ id: "stop", label: t("sidebar.stopSession"), icon: "stop", onSelect: () => run(() => store.stopSession(session.session_id)) }]
      : [];

  const sessionMenu = (group: SidebarGroup, session: SessionSummary): ContextMenuItem[] => {
    const index = group.visible.findIndex((s) => s.session_id === session.session_id);
    const moveTargets: ContextMenuItem[] = [
      ...projects.map((project) => ({
        id: `project:${project.project_id}`,
        label: project.name,
        icon: session.project_id === project.project_id ? ("check" as const) : ("project" as const),
        disabled: session.project_id === project.project_id,
        onSelect: () => run(() => moveSessionToProject(session, project.project_id)),
      })),
      {
        id: "project:none",
        label: t("sidebar.noProject"),
        icon: session.project_id ? ("x" as const) : ("check" as const),
        disabled: !session.project_id,
        onSelect: () => run(() => moveSessionToProject(session, null)),
      },
    ];
    // 選択中セッションが現在のワークスペースに実在し、別セッションを右クリックしたときだけ分割を出す。
    const activeInCurrentWorkspace =
      Boolean(activeSessionId) &&
      sessions.some((item) => item.session_id === activeSessionId && item.workspace_id === activeId);
    const canSplitThisSession =
      activeInCurrentWorkspace && session.workspace_id === activeId && session.session_id !== activeSessionId;
    const split = canSplitThisSession ? splitItems(session) : [];
    return [
      { id: "open", label: t("sidebar.open", { defaultValue: "開く" }), icon: "chat", onSelect: () => openSession(session) },
      ...split,
      { id: "rename", label: t("sidebar.rename"), icon: "edit", onSelect: () => setRenaming({ kind: "session", id: session.session_id }) },
      { id: "move-project", label: t("sidebar.moveToProject"), icon: "project", children: moveTargets },
      completedItem(session),
      { id: "up", label: t("sidebar.moveUp"), icon: "chevronUp", disabled: index <= 0, onSelect: () => shiftSession(group, session, -1) },
      {
        id: "down",
        label: t("sidebar.moveDown"),
        icon: "chevronDown",
        disabled: index < 0 || index >= group.visible.length - 1,
        onSelect: () => shiftSession(group, session, 1),
      },
      ...glossaryItem({
        scope: "session",
        workspace_id: session.workspace_id,
        session_id: session.session_id,
        ...(session.project_id ? { project_id: session.project_id } : {}),
      }),
      ...stopItems(session),
      ...restartItems(session),
      { type: "separator" },
      { id: "delete", label: t("sidebar.deleteSession"), icon: "trash", danger: true, onSelect: () => removeSession(session) },
    ];
  };

  const createRequestFor = (group: SidebarGroup): CreateRequest =>
    group.kind === "workspace" ? { workspaceId: group.scratch ? null : group.id! } : { projectId: group.id };

  const removeWorkspace = (workspace: WorkspaceRecord) => {
    if (window.confirm(t("workspaces.deleteConfirm", { name: workspace.name }))) {
      run(() => store.deleteWorkspace(workspace.workspace_id));
    }
  };

  const removeProject = (project: ProjectRecord) => {
    if (window.confirm(t("projects.deleteConfirm", { name: project.name }))) run(() => store.deleteProject(project.project_id));
  };

  const removeSession = (session: SessionSummary) => {
    const message = t("sidebar.deleteSessionConfirm", { defaultValue: "セッション「{{name}}」を削除しますか？", name: session.title });
    if (window.confirm(message)) run(() => store.deleteSession(session.session_id, session.status === "running"));
  };

  const commitRename = (next: string) => {
    const target = renaming;
    setRenaming(null);
    if (!target) return;
    run(() =>
      target.kind === "workspace"
        ? store.updateWorkspace({ workspace_id: target.id, name: next })
        : store.updateSession({ session_id: target.id, title: next, update_project: false, update_model: false, update_reasoning_effort: false }),
    );
  };

  // --- ドラッグ＆ドロップ ---------------------------------------------------------

  const startDrag = (event: DragEvent<HTMLElement>, item: DragItem) => {
    // 名前編集欄からのドラッグだけは文字選択として扱い、並べ替えを始めない。
    if ((event.target as Element).closest("input, textarea, select")) return;
    event.stopPropagation();
    drag.current = item;
    event.dataTransfer.effectAllowed = "move";
    event.dataTransfer.setData(DRAG_MIME, JSON.stringify(item));
    event.dataTransfer.setData("text/plain", item.id);
  };

  const endDrag = () => {
    drag.current = null;
    setDrop(null);
  };

  const positionOf = (event: DragEvent<HTMLElement>, inside: boolean): DropPosition =>
    inside ? "inside" : dropPosition(event.clientY, event.currentTarget.getBoundingClientRect());

  /** 受け入れ可能なドロップ先なら挿入位置を示し、ドロップを許可する。セッションをグループ見出しへ運ぶ場合は `inside`。 */
  const overTarget = (event: DragEvent<HTMLElement>, key: string, accepts: (item: DragItem) => boolean, header: boolean) => {
    const item = drag.current;
    if (!item || !accepts(item)) return;
    event.preventDefault();
    event.stopPropagation();
    event.dataTransfer.dropEffect = "move";
    const position = positionOf(event, header && item.kind === "session");
    if (drop?.key !== key || drop.position !== position) setDrop({ key, position });
  };

  /** 子要素間の移動では消さず、ドロップ先の外へ出たときだけ表示を外す。 */
  const leaveTarget = (event: DragEvent<HTMLElement>, key: string) => {
    if (event.currentTarget.contains(event.relatedTarget as Node | null)) return;
    if (drop?.key === key) setDrop(null);
  };

  const acceptsGroup = (group: SidebarGroup) => (item: DragItem) =>
    item.kind === "session" ? item.groupKey !== group.key && group.kind !== "workspace" : item.kind === group.kind && item.id !== group.id;

  const acceptsSession = (group: SidebarGroup, target: SessionSummary) => (item: DragItem) =>
    item.kind === "session" && item.id !== target.session_id && (item.groupKey === group.key || group.kind !== "workspace");

  /** セッションを別プロジェクト（または「プロジェクトなし」）へ移し、移動先での並び順を確定する。 */
  const moveIntoGroup = (session: SessionSummary, group: SidebarGroup, orderedIds: string[]) =>
    run(async () => {
      await moveSessionToProject(session, group.id);
      await reorderGroupSessions(group, orderedIds);
    });

  const dropOnGroup = (event: DragEvent<HTMLElement>, group: SidebarGroup) => {
    const item = drag.current;
    endDrag();
    if (!item || !acceptsGroup(group)(item)) return;
    event.preventDefault();
    event.stopPropagation();
    if (item.kind === "session") {
      const session = sessionMap[item.id];
      if (session) moveIntoGroup(session, group, [...group.orderedIds, item.id]);
      return;
    }
    const kind = item.kind as "workspace" | "project";
    const after = positionOf(event, false) === "after";
    run(() => reorderGroups(kind, moveId(groupIds(kind), item.id, group.id!, after)));
  };

  const dropOnSession = (event: DragEvent<HTMLElement>, group: SidebarGroup, target: SessionSummary) => {
    const item = drag.current;
    endDrag();
    if (!item || !acceptsSession(group, target)(item)) return;
    event.preventDefault();
    event.stopPropagation();
    const session = sessionMap[item.id];
    if (!session) return;
    const after = positionOf(event, false) === "after";
    if (item.groupKey === group.key) {
      run(() => reorderGroupSessions(group, moveId(group.orderedIds, item.id, target.session_id, after)));
    } else {
      moveIntoGroup(session, group, moveId([...group.orderedIds, item.id], item.id, target.session_id, after));
    }
  };

  const dragHandle = (
    <span className="nx-sb-drag-handle" title={t("sidebar.dragHandle")} aria-hidden="true">
      <Icon name="grip" />
    </span>
  );

  // --- 描画 ---------------------------------------------------------------------

  const renderSession = (group: SidebarGroup, session: SessionSummary) => {
    const tone = sidebarSessionTone(
      session,
      leaseWaitSessions.has(session.session_id),
      blockingAttentionSessions.has(session.session_id),
    );
    const modelMeta = sessionModelMeta(session);
    const pending = pendingBySession.get(session.session_id) ?? 0;
    const workspace = workspaces[session.workspace_id];
    const project = session.project_id ? projectById.get(session.project_id) : undefined;
    const badge = groupMode === "project" || !project
      ? workspace?.is_scratch
        ? { name: workspaceName(workspace), color: "var(--nx-text-muted)" }
        : { name: workspace?.name ?? session.workspace_id, color: colorFor(session.workspace_id) }
      : { name: project.name, color: colorFor(project.project_id, project.color) };
    const branch = branchOf(session);
    const lastActivity = session.last_output_at_ms ?? session.updated_at_ms;
    const startedAt = session.last_turn_started_at_ms ?? session.updated_at_ms;
    const key = `session:${session.session_id}`;
    const items = () => sessionMenu(group, session);
    const renamingSession = renaming?.kind === "session" && renaming.id === session.session_id;
    const sessionDraggable = !renamingSession;
    const isSelected = activeSessionId !== null && activeSessionId !== undefined && session.session_id === activeSessionId;
    const isSplitOpen = !isSelected && Boolean(openSessionIds?.includes(session.session_id));
    return (
      <li
        key={session.session_id}
        className="nx-sb-session"
        data-selected={isSelected || undefined}
        aria-current={isSelected || undefined}
        data-split-open={isSplitOpen || undefined}
        data-drop={drop?.key === key ? drop.position : undefined}
        draggable={sessionDraggable}
        onDragStart={sessionDraggable ? (e) => startDrag(e, { kind: "session", id: session.session_id, groupKey: group.key }) : undefined}
        onDragEnd={endDrag}
        onDragOver={(e) => overTarget(e, key, acceptsSession(group, session), false)}
        onDragLeave={(e) => leaveTarget(e, key)}
        onDrop={(e) => dropOnSession(e, group, session)}
        onContextMenu={(e) => openMenu(e, session.title, items())}
      >
        {dragHandle}
        {renamingSession ? (
          <div className="nx-sb-session-main">
            <Monogram name={badge.name} color={badge.color} />
            <InlineRename value={session.title} onCommit={commitRename} onCancel={() => setRenaming(null)} />
          </div>
        ) : (
          <button type="button" className="nx-sb-session-main" draggable onClick={() => openSession(session)}>
            <Monogram name={badge.name} color={badge.color} />
            <span className="nx-sb-session-body">
              <span className="nx-sb-session-title">
                <span className="tone-dot" data-tone={tone} title={t(`sessionStatus.${tone}`)} />
                <span className="nx-sb-session-title-text">{session.title}</span>
              </span>
              <span className="nx-sb-session-meta">
                <ModelIcon model={modelMeta.modelId} driverId={session.driver_id} size={14} />
                <span className="nx-sb-ellipsis nx-sb-model" title={modelMeta.title}>
                  {modelMeta.label}
                </span>
                {groupMode === "project" && workspace && <span className="nx-sb-ws-badge">{workspaceName(workspace)}</span>}
                {branch && (
                  <span className="nx-sb-branch mono">
                    <Icon name="branch" />
                    {branch}
                  </span>
                )}
                <span className="nx-sb-spacer" />
                {session.status === "running" ? (
                  tone === "attention" ? (
                    <span className="nx-sb-waiting" data-tone="attention">
                      {t("sidebar.waitingForAnswer", { defaultValue: "回答待ち" })}
                    </span>
                  ) : tone === "lease-wait" ? (
                    <span className="nx-sb-waiting" data-tone="lease-wait">
                      {t("sessionStatus.lease-wait")}
                    </span>
                  ) : (
                    <RunningDuration startedAt={startedAt} />
                  )
                ) : (
                  <time className="nx-sb-elapsed" dateTime={new Date(lastActivity).toISOString()} title={labels.exact(lastActivity)}>
                    {labels.elapsed(now - lastActivity)}
                  </time>
                )}
              </span>
            </span>
          </button>
        )}
        {isSplitOpen && (
          <span className="nx-sb-split-badge" title={t("sidebar.splitBadge")} aria-label={t("sidebar.splitBadge")} role="img">
            <Icon name="splitVertical" />
          </span>
        )}
        {pending > 0 && (
          <span className="count-badge" title={t("sessions.pendingAttention", { count: pending })}>
            {pending}
          </span>
        )}
        <button
          type="button"
          className="icon-button ghost nx-sb-reveal"
          aria-label={t("sidebar.moreActions", { defaultValue: "{{name}} の操作", name: session.title })}
          aria-haspopup="menu"
          onClick={(e) => openMenu(e, session.title, items())}
        >
          <Icon name="moreHorizontal" />
        </button>
      </li>
    );
  };

  const renderGroup = (group: SidebarGroup) => {
    const collapsed = !searching && group.collapsed;
    const total = group.orderedIds.filter((id) => visibleIds.has(id)).length;
    const groupBusy = collapsed && group.visible.some((s) => s.status === "running" || pendingBySession.has(s.session_id));
    const isActive = group.kind === "workspace" && group.id === activeId;
    const items = () => groupMenu(group);
    const sessionsId = `nx-sb-sessions-${group.key}`;
    const renamingGroup = group.kind === "workspace" && renaming?.kind === "workspace" && renaming.id === group.id;
    const draggable = group.kind !== "none" && !renamingGroup;
    return (
      <li key={group.key} className="nx-sb-group" data-kind={group.kind}>
        <div
          className="nx-sb-group-header"
          aria-current={isActive || undefined}
          data-drop={drop?.key === group.key ? drop.position : undefined}
          draggable={draggable}
          onDragStart={
            draggable ? (e) => startDrag(e, { kind: group.kind as "workspace" | "project", id: group.id!, groupKey: group.key }) : undefined
          }
          onDragEnd={endDrag}
          onDragOver={(e) => overTarget(e, group.key, acceptsGroup(group), true)}
          onDragLeave={(e) => leaveTarget(e, group.key)}
          onDrop={(e) => dropOnGroup(e, group)}
          onContextMenu={(e) => openMenu(e, group.name, items())}
        >
          {draggable && dragHandle}
          <button
            type="button"
            className="icon-button ghost nx-sb-chevron"
            aria-expanded={!collapsed}
            aria-controls={group.visible.length > 0 ? sessionsId : undefined}
            aria-label={collapsed ? t("sidebar.expand") : t("sidebar.collapse")}
            onClick={() => toggleCollapse(group)}
          >
            <span className="nx-collapsible-chevron" data-open={!collapsed}>
              <Icon name="chevronRight" />
            </span>
          </button>
          {renamingGroup ? (
            <InlineRename value={group.name} onCommit={commitRename} onCancel={() => setRenaming(null)} />
          ) : (
            <button
              type="button"
              className="nx-sb-group-main"
              title={group.path}
              draggable={draggable}
              onClick={() => (group.kind === "workspace" ? store.setActiveWorkspace(group.id!) : toggleCollapse(group))}
            >
              <Monogram name={group.name} color={group.color} />
              <span className="nx-sb-group-name">{group.name}</span>
              {group.branch && <span className="nx-sb-branch mono">{group.branch}</span>}
              {group.rootMissing && (
                <span
                  className="nx-sb-missing"
                  data-root-missing="true"
                  role="img"
                  title={t("workspaceMissing.title")}
                  aria-label={t("workspaceMissing.badge")}
                >
                  {t("workspaceMissing.badge")}
                </span>
              )}
            </button>
          )}
          {groupBusy && <span className="tone-dot" data-tone="running" />}
          <span className="nx-sb-count">{total}</span>
          <button
            type="button"
            className="icon-button ghost nx-sb-reveal"
            aria-label={t("sidebar.newSessionIn", { defaultValue: "{{name}} に新規セッション", name: group.name })}
            onClick={() => setCreating(createRequestFor(group))}
          >
            <Icon name="plus" />
          </button>
          <button
            type="button"
            className="icon-button ghost nx-sb-reveal"
            aria-label={t("sidebar.moreActions", { defaultValue: "{{name}} の操作", name: group.name })}
            aria-haspopup="menu"
            onClick={(e) => openMenu(e, group.name, items())}
          >
            <Icon name="moreHorizontal" />
          </button>
        </div>
        {group.visible.length > 0 && (
          <Collapsible id={sessionsId} open={!collapsed}>
            <ul className="nx-sb-sessions">{group.visible.map((session) => renderSession(group, session))}</ul>
          </Collapsible>
        )}
      </li>
    );
  };

  // --- PC グループ（接続先 PC のセッション） -----------------------------------------

  const peerPending = useMemo(() => {
    const counts = new Map<string, number>();
    for (const { item } of peerGroup?.peer_attentions ?? []) {
      if (item.status === "pending") counts.set(item.session_id, (counts.get(item.session_id) ?? 0) + 1);
    }
    return counts;
  }, [peerGroup]);
  const peerVisible = useMemo(() => {
    const byPeer = new Map<string, PeerSessionRecord[]>();
    const shown = peerMatched
      .filter((r) => (r.session.completed_at_ms !== undefined) === (tab === "completed"))
      .sort((a, b) => a.session.sort_order - b.session.sort_order || b.session.updated_at_ms - a.session.updated_at_ms);
    for (const record of shown) byPeer.set(record.peer_id, [...(byPeer.get(record.peer_id) ?? []), record]);
    return byPeer;
  }, [peerMatched, tab]);
  const shownPeerMembers = searching ? peerMembers.filter((m) => (peerVisible.get(m.peer_id)?.length ?? 0) > 0) : peerMembers;

  const updatePeerCollapse = (next: PeerCollapse) => {
    setPeerCollapse(next);
    writePeerCollapse(next);
  };
  const togglePeerSection = () => updatePeerCollapse({ ...peerCollapse, section: !peerCollapse.section });
  const togglePeer = (peerId: string) =>
    updatePeerCollapse({
      ...peerCollapse,
      peers: peerCollapse.peers.includes(peerId) ? peerCollapse.peers.filter((id) => id !== peerId) : [...peerCollapse.peers, peerId],
    });

  const openPeerSession = (session: SessionSummary) => onOpen(session.workspace_id, { kind: "session", sessionId: session.session_id });

  /** 接続先 PC のセッションはローカルのプロジェクト割り当て・並べ替えを持たないため、それ以外の操作だけを出す。 */
  const peerSessionMenu = (session: SessionSummary): ContextMenuItem[] => [
    { id: "open", label: t("sidebar.open", { defaultValue: "開く" }), icon: "chat", onSelect: () => openPeerSession(session) },
    ...(activeSessionId && activeSessionId !== session.session_id ? splitItems(session) : []),
    { id: "rename", label: t("sidebar.rename"), icon: "edit", onSelect: () => setRenaming({ kind: "session", id: session.session_id }) },
    completedItem(session),
    ...stopItems(session),
    ...restartItems(session),
    { type: "separator" },
    { id: "delete", label: t("sidebar.deleteSession"), icon: "trash", danger: true, onSelect: () => removeSession(session) },
  ];

  const renderPeerSession = ({ peer_id, session }: PeerSessionRecord) => {
    const tone = sidebarSessionTone(
      session,
      leaseWaitSessions.has(session.session_id),
      blockingAttentionSessions.has(session.session_id),
    );
    const modelMeta = sessionModelMeta(session, peer_id);
    const pending = peerPending.get(session.session_id) ?? 0;
    const workspaceLabel = peerWorkspaceNames.get(`${peer_id}:${session.workspace_id}`);
    const lastActivity = session.last_output_at_ms ?? session.updated_at_ms;
    const startedAt = session.last_turn_started_at_ms ?? session.updated_at_ms;
    const items = () => peerSessionMenu(session);
    const renamingSession = renaming?.kind === "session" && renaming.id === session.session_id;
    const isSelected = activeSessionId !== null && activeSessionId !== undefined && session.session_id === activeSessionId;
    const isSplitOpen = !isSelected && Boolean(openSessionIds?.includes(session.session_id));
    return (
      <li
        key={session.session_id}
        className="nx-sb-session nx-sb-peer-session"
        data-selected={isSelected || undefined}
        aria-current={isSelected || undefined}
        data-split-open={isSplitOpen || undefined}
        onContextMenu={(e) => openMenu(e, session.title, items())}
      >
        {renamingSession ? (
          <div className="nx-sb-session-main">
            <InlineRename value={session.title} onCommit={commitRename} onCancel={() => setRenaming(null)} />
          </div>
        ) : (
          <button type="button" className="nx-sb-session-main" onClick={() => openPeerSession(session)}>
            <span className="nx-sb-session-body">
              <span className="nx-sb-session-title">
                <span className="tone-dot" data-tone={tone} title={t(`sessionStatus.${tone}`)} />
                <span className="nx-sb-session-title-text">{session.title}</span>
              </span>
              <span className="nx-sb-session-meta">
                <ModelIcon model={modelMeta.modelId} driverId={session.driver_id} size={14} />
                <span className="nx-sb-ellipsis nx-sb-model" title={modelMeta.title}>
                  {modelMeta.label}
                </span>
                {workspaceLabel && <span className="nx-sb-ws-badge">{workspaceLabel}</span>}
                <span className="nx-sb-spacer" />
                {session.status === "running" ? (
                  tone === "attention" ? (
                    <span className="nx-sb-waiting" data-tone="attention">
                      {t("sidebar.waitingForAnswer", { defaultValue: "回答待ち" })}
                    </span>
                  ) : tone === "lease-wait" ? (
                    <span className="nx-sb-waiting" data-tone="lease-wait">
                      {t("sessionStatus.lease-wait")}
                    </span>
                  ) : (
                    <RunningDuration startedAt={startedAt} />
                  )
                ) : (
                  <time className="nx-sb-elapsed" dateTime={new Date(lastActivity).toISOString()} title={labels.exact(lastActivity)}>
                    {labels.elapsed(now - lastActivity)}
                  </time>
                )}
              </span>
            </span>
          </button>
        )}
        {isSplitOpen && (
          <span className="nx-sb-split-badge" title={t("sidebar.splitBadge")} aria-label={t("sidebar.splitBadge")} role="img">
            <Icon name="splitVertical" />
          </span>
        )}
        {pending > 0 && (
          <span className="count-badge" title={t("sessions.pendingAttention", { count: pending })}>
            {pending}
          </span>
        )}
        <button
          type="button"
          className="icon-button ghost nx-sb-reveal"
          aria-label={t("sidebar.moreActions", { defaultValue: "{{name}} の操作", name: session.title })}
          aria-haspopup="menu"
          onClick={(e) => openMenu(e, session.title, items())}
        >
          <Icon name="moreHorizontal" />
        </button>
      </li>
    );
  };

  const renderPeerMember = (member: PeerMemberSummary) => {
    const visible = peerVisible.get(member.peer_id) ?? [];
    const collapsed = !searching && peerCollapse.peers.includes(member.peer_id);
    const bodyId = `nx-sb-peer-${member.peer_id}`;
    const statusLabel = t(PEER_STATUS_LABELS[member.status]);
    return (
      <li key={member.peer_id} className="nx-sb-peer-member" data-status={member.status}>
        <div className="nx-sb-group-header nx-sb-peer-member-header">
          <button
            type="button"
            className="icon-button ghost nx-sb-chevron"
            aria-expanded={!collapsed}
            aria-controls={bodyId}
            aria-label={collapsed ? t("sidebar.expand") : t("sidebar.collapse")}
            onClick={() => togglePeer(member.peer_id)}
          >
            <span className="nx-collapsible-chevron" data-open={!collapsed}>
              <Icon name="chevronRight" />
            </span>
          </button>
          <button type="button" className="nx-sb-group-main" onClick={() => togglePeer(member.peer_id)}>
            <span className="nx-sb-peer-dot" data-status={member.status} title={statusLabel} />
            <span className="nx-sb-group-name">{member.display_name}</span>
          </button>
          {member.status !== "online" && (
            <span className="nx-sb-peer-pill" data-status={member.status}>
              {statusLabel}
            </span>
          )}
          <span className="nx-sb-count">{visible.length}</span>
          {onNewPeerSession && (
            <button
              type="button"
              className="icon-button ghost"
              aria-label={t("peerGroup.sidebarNewSession")}
              title={t("peerGroup.sidebarNewSession")}
              disabled={member.status !== "online"}
              onClick={() => onNewPeerSession(member.peer_id)}
            >
              <Icon name="plus" />
            </button>
          )}
        </div>
        <Collapsible id={bodyId} open={!collapsed}>
          {visible.length > 0 ? (
            <ul className="nx-sb-sessions">{visible.map(renderPeerSession)}</ul>
          ) : (
            <p className="nx-sb-peer-empty">{t("peerGroup.sidebarNoSessions")}</p>
          )}
        </Collapsible>
      </li>
    );
  };

  const renderPeerSection = () => {
    const group = peerGroup?.group;
    if (!group || (searching && shownPeerMembers.length === 0)) return null;
    const title = group.name || t("peerGroup.sidebarGroupTitle");
    const online = peerMembers.filter((m) => m.status === "online").length;
    const collapsed = !searching && peerCollapse.section;
    return (
      <section className="nx-sb-peer-group" aria-label={title}>
        <div className="nx-sb-group-header nx-sb-peer-section-header">
          <button
            type="button"
            className="icon-button ghost nx-sb-chevron"
            aria-expanded={!collapsed}
            aria-controls="nx-sb-peer-body"
            aria-label={collapsed ? t("sidebar.expand") : t("sidebar.collapse")}
            onClick={togglePeerSection}
          >
            <span className="nx-collapsible-chevron" data-open={!collapsed}>
              <Icon name="chevronRight" />
            </span>
          </button>
          <button type="button" className="nx-sb-group-main" onClick={togglePeerSection}>
            <Icon name="server" />
            <span className="nx-sb-group-name">{title}</span>
          </button>
          {peerMembers.length > 0 && (
            <span className="nx-sb-peer-online">{t("peerGroup.sidebarOnlineCount", { online, total: peerMembers.length })}</span>
          )}
          {onManagePeerGroup && (
            <button
              type="button"
              className="icon-button ghost"
              aria-label={t("peerGroup.sidebarManageAction")}
              title={t("peerGroup.sidebarManageAction")}
              onClick={onManagePeerGroup}
            >
              <Icon name="settings" />
            </button>
          )}
        </div>
        <Collapsible id="nx-sb-peer-body" open={!collapsed}>
          {peerMembers.length === 0 ? (
            <div className="nx-sb-peer-empty-state">
              <p className="nx-sb-peer-empty">{t("peerGroup.sidebarGroupEmpty")}</p>
              {onManagePeerGroup && (
                <button type="button" className="button" onClick={onManagePeerGroup}>
                  {t("peerGroup.sidebarManageAction")}
                </button>
              )}
            </div>
          ) : (
            <ul className="nx-sb-peer-members">{shownPeerMembers.map(renderPeerMember)}</ul>
          )}
        </Collapsible>
      </section>
    );
  };

  const onSearchKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === "Escape" && query) {
      event.preventDefault();
      setQuery("");
    }
  };

  const projectMode = groupMode === "project";

  return (
    <aside className="sidebar nx-sb" data-sidebar-root="true">
      <div className="nx-sb-header">
        <div className="nx-sb-search" role="search">
          <Icon name="search" />
          <input
            type="search"
            value={query}
            aria-label={t("sidebar.searchPlaceholder")}
            placeholder={t("sidebar.searchPlaceholder")}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={onSearchKeyDown}
          />
          {query && (
            <button type="button" className="icon-button ghost" aria-label={t("sidebar.clearSearch")} onClick={() => setQuery("")}>
              <Icon name="x" />
            </button>
          )}
        </div>
        <div className="nx-sb-segment" role="group" aria-label={t("sidebar.groupMode", { defaultValue: "表示グループ" })}>
          <button
            type="button"
            aria-pressed={!projectMode}
            aria-label={t("sidebar.groupByWorkspace")}
            title={t("sidebar.groupByWorkspace")}
            onClick={() => store.setSidebarGroupMode("workspace")}
          >
            {t("sidebar.groupByWorkspaceShort")}
          </button>
          <button
            type="button"
            aria-pressed={projectMode}
            aria-label={t("sidebar.groupByProject")}
            title={t("sidebar.groupByProject")}
            onClick={() => store.setSidebarGroupMode("project")}
          >
            {t("sidebar.groupByProjectShort")}
          </button>
        </div>
        <div className="nx-sb-toolbar">
          <button
            type="button"
            className="button nx-sb-new-session"
            title={t("sidebar.newSession")}
            onClick={() => setCreating({})}
          >
            <Icon name="edit" />
            <span>{t("sidebar.newSession")}</span>
          </button>
          <button
            type="button"
            className="icon-button ghost nx-sb-new-scratch"
            aria-label={t("sidebar.newScratchSession")}
            title={t("sidebar.newScratchSession")}
            onClick={() => (onNewScratchSession ? onNewScratchSession() : setCreating({ workspaceId: null }))}
          >
            <Icon name="file" />
          </button>
          <button
            type="button"
            className="icon-button ghost"
            aria-label={projectMode ? t("sidebar.newProject") : t("workspaces.add")}
            title={projectMode ? t("sidebar.newProject") : t("workspaces.add")}
            aria-expanded={projectMode ? undefined : addingWorkspace}
            onClick={() => (projectMode ? setEditingProject("new") : setAddingWorkspace(!addingWorkspace))}
          >
            <Icon name={!projectMode && addingWorkspace ? "x" : "plus"} />
          </button>
        </div>
        <div className="nx-sb-tabs" role="tablist" aria-label={t("sidebar.statusTabs", { defaultValue: "セッションの状態" })}>
          {(["active", "completed"] as const).map((value) => (
            <button key={value} type="button" role="tab" aria-selected={tab === value} onClick={() => setTab(value)}>
              {t(value === "active" ? "sidebar.activeTab" : "sidebar.completedTab")} ({counts[value]})
            </button>
          ))}
        </div>
      </div>
      <div className="nx-sb-scroll">
        {addingWorkspace && !projectMode && <WorkspaceAddForm onDone={() => setAddingWorkspace(false)} />}
        <FormError error={error} />
        {workspaceOrder.length === 0 ? (
          <p className="side-empty">{t("workspaces.empty")}</p>
        ) : shownGroups.length === 0 ? (
          (!peerGroup?.group || shownPeerMembers.length === 0) && <p className="side-empty">{t("sidebar.noMatches")}</p>
        ) : (
          <ul className="nx-sb-groups">{shownGroups.map(renderGroup)}</ul>
        )}
        {renderPeerSection()}
      </div>
      <footer className="nx-sb-footer">
        <button
          type="button"
          className="nx-sb-remote-btn"
          disabled={!activeId}
          onClick={() => (onOpenRemoteTool ? onOpenRemoteTool("leases") : activeId && onOpen(activeId, { kind: "lease-monitor" }))}
        >
          <Icon name="server" />
          <span>{t("sidebar.remoteTools")}</span>
        </button>
        <SearchSection onOpen={onOpen} />
      </footer>
      {menu && (
        <Suspense fallback={null}>
          <ContextMenu
            open
            x={menu.x}
            y={menu.y}
            items={menu.items}
            ariaLabel={menu.label}
            returnFocusTo={menu.anchor}
            onClose={closeMenu}
          />
        </Suspense>
      )}
      {creating && (
        <Suspense fallback={null}>
          <SessionCreateModal
            initialWorkspaceId={creating.workspaceId}
            initialProjectId={creating.projectId}
            onClose={() => setCreating(null)}
            onCreated={(session) => {
              setCreating(null);
              openSession(session);
            }}
            onOpenProviderSettings={
              onOpenProviderSettings &&
              (() => {
                setCreating(null);
                onOpenProviderSettings();
              })
            }
          />
        </Suspense>
      )}
      {editingProject && (
        <Suspense fallback={null}>
          <ProjectManageModal
            project={editingProject === "new" ? undefined : editingProject}
            onClose={closeProjectModal}
          />
        </Suspense>
      )}
    </aside>
  );
}

function SearchSection({ onOpen }: { onOpen: OpenPanel }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const results = useCoreState((s) => s.searchResults);
  const searchedQuery = useCoreState((s) => s.searchQuery);
  const [query, setQuery] = useState("");
  const input = useRef<HTMLInputElement>(null);
  const action = useAction();

  const submit = (event: FormEvent) => {
    event.preventDefault();
    void action.run(() => store.search(query));
  };

  /** 入力と検索結果をまとめて消す。結果の消去は Enter を待たずに行う。 */
  const clear = () => {
    setQuery("");
    void store.search("");
  };

  const onKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key !== "Escape" || event.nativeEvent.isComposing || event.keyCode === 229 || !(query || searchedQuery)) return;
    event.preventDefault();
    clear();
  };

  return (
    <Section title={t("search.title")}>
      <form className="search-form" role="search" onSubmit={submit}>
        <div className="nx-sb-search">
          <input
            ref={input}
            type="search"
            value={query}
            aria-label={t("search.placeholder")}
            placeholder={t("search.placeholder")}
            onChange={(e) => {
              setQuery(e.target.value);
              if (!e.target.value.trim()) void store.search("");
            }}
            onKeyDown={onKeyDown}
          />
          {(query || searchedQuery) && (
            <button
              type="button"
              className="icon-button ghost"
              aria-label={t("search.clear")}
              title={t("search.clear")}
              onClick={() => {
                clear();
                input.current?.focus();
              }}
            >
              <Icon name="x" />
            </button>
          )}
        </div>
        <button
          type="submit"
          className="icon-button"
          aria-label={t("search.submit")}
          title={t("search.submit")}
          disabled={action.pending}
        >
          <Icon name="search" />
        </button>
      </form>
      <FormError error={action.failure === null ? null : formatUserErrorMessage(action.failure)} />
      {searchedQuery && results.length === 0 && <p className="side-empty">{t("search.empty")}</p>}
      {results.length > 0 && (
        <ul className="side-list nx-sb-search-results">
          {results.map((hit) => (
            <li key={`${hit.session_id}:${hit.seq_id}`} className="side-item">
              <button
                type="button"
                className="side-item-main"
                onClick={() => {
                  store.setActiveWorkspace(hit.workspace_id);
                  onOpen(hit.workspace_id, { kind: "session", sessionId: hit.session_id });
                }}
              >
                <span className="side-item-title">{hit.session_title}</span>
                <span className="side-item-snippet">{hit.snippet}</span>
              </button>
            </li>
          ))}
        </ul>
      )}
    </Section>
  );
}

export default Sidebar;
