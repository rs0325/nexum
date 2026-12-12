import type {
  AttentionDecision,
  AttentionItem,
  CanvasGetGraphResult,
  CanvasLayout,
  CanvasPosition,
  CanvasViewport,
  DaemonEvent,
  DriverDescriptor,
  HarnessDeleteParams,
  HarnessInspectPromptParams,
  HarnessInspectPromptResult,
  HarnessSaveParams,
  HarnessSaveResult,
  HarnessSummary,
  NormalizedAgentEvent,
  ProviderKeyStatus,
  ProviderPresetDescriptor,
  PtyCreateParams,
  PtyInfo,
  SessionCreateParams,
  SessionSearchHit,
  SessionSummary,
  WorkflowRunDetail,
  WorkflowRunParams,
  WorkspaceCreateParams,
  WorkspaceRecord,
  WorktreeCreateParams,
  WorktreeDiffParams,
  WorktreeDiffResult,
  WorktreeInfo,
  WsServerEnvelope,
} from "@nexum/rpc-types";
import type { RpcCaller, SyncHandler } from "../daemon-client";
import { applyAgentEvent, emptyTimeline, type SessionTimeline } from "./timeline";

/**
 * `offline`: WS 未接続 / `hydrating`: 初期取得中 / `replaying`: `last_seq_id` 以降のリプレイ受信中 /
 * `live`: 同期済み / `error`: ハイドレーション失敗（再接続で取り直す）。
 */
export type SyncStatus = "offline" | "hydrating" | "replaying" | "live" | "error";

/** トップバーで即時切替する 3 ビューと、ヘッダーの起動ボタンから開く Harness Studio。 */
export type ActiveView = "dock" | "canvas" | "inbox" | "studio";

export interface PtyView {
  info: PtyInfo;
  exited: boolean;
  exitCode?: number;
}

export interface CoreState {
  workspaces: Record<string, WorkspaceRecord>;
  workspaceOrder: string[];
  activeWorkspaceId: string | null;
  worktreesByWorkspace: Record<string, WorktreeInfo[]>;
  drivers: DriverDescriptor[];
  sessions: Record<string, SessionSummary>;
  /** `session.events` を取得したセッションだけを保持する。 */
  sessionTurns: Record<string, SessionTimeline>;
  /** `session.events` の取得に失敗したセッションのエラー。 */
  sessionLoadErrors: Record<string, string>;
  ptys: Record<string, PtyView>;
  searchQuery: string;
  searchResults: SessionSearchHit[];
  activeView: ActiveView;
  attentionItems: Record<string, AttentionItem>;
  /** `canvas.get_graph` を取得したワークスペースだけを保持する。 */
  canvasGraphs: Record<string, CanvasGetGraphResult>;
  /** セッションごとの未送信プロンプト。ビュー切替やパネル再配置でも入力を失わない。 */
  sessionDrafts: Record<string, string>;
  /** `harness.list` を取得したワークスペースだけを保持する。 */
  harnessesByWorkspace: Record<string, HarnessSummary[]>;
  providerPresets: ProviderPresetDescriptor[];
  providerKeyStatuses: ProviderKeyStatus[];
  /** OS キーリングが利用可能か。`secret.list_provider_keys` の取得前は `false`。 */
  providerKeyBackendAvailable: boolean;
  providerKeyBackendReason?: string;
  /** `workflow.list` の取得結果と以降の `workflow_run_updated`。作成の新しい順。 */
  workflowRunsByWorkspace: Record<string, WorkflowRunDetail[]>;
  /** 再接続時に `last_seq_id` として渡す、取りこぼしがないと確定した `seq_id`。 */
  lastConfirmedSeqId: number;
  /** 適用済みの最大 `seq_id`。これ以下の状態変更封筒は重複として無視する。 */
  highestSeenSeqId: number;
  isReplaying: boolean;
  /** 初期ハイドレーションが一度でも完了したか。 */
  hydrated: boolean;
  connectionStatus: SyncStatus;
  lastError: string | null;
}

const EVENTS_PAGE_LIMIT = 500;

function initialState(): CoreState {
  return {
    workspaces: {},
    workspaceOrder: [],
    activeWorkspaceId: null,
    worktreesByWorkspace: {},
    drivers: [],
    sessions: {},
    sessionTurns: {},
    sessionLoadErrors: {},
    ptys: {},
    searchQuery: "",
    searchResults: [],
    activeView: "dock",
    attentionItems: {},
    canvasGraphs: {},
    sessionDrafts: {},
    harnessesByWorkspace: {},
    providerPresets: [],
    providerKeyStatuses: [],
    providerKeyBackendAvailable: false,
    workflowRunsByWorkspace: {},
    lastConfirmedSeqId: 0,
    highestSeenSeqId: 0,
    isReplaying: false,
    hydrated: false,
    connectionStatus: "offline",
    lastError: null,
  };
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function omit<T>(record: Record<string, T>, key: string): Record<string, T> {
  const { [key]: _removed, ...rest } = record;
  return rest;
}

function upsertWorkspace(state: CoreState, workspace: WorkspaceRecord): CoreState {
  const id = workspace.workspace_id;
  return {
    ...state,
    workspaces: { ...state.workspaces, [id]: workspace },
    workspaceOrder: state.workspaceOrder.includes(id) ? state.workspaceOrder : [...state.workspaceOrder, id],
    activeWorkspaceId: state.activeWorkspaceId ?? id,
  };
}

function omitKeys<T>(record: Record<string, T>, keys: Set<string>): Record<string, T> {
  return Object.fromEntries(Object.entries(record).filter(([key]) => !keys.has(key)));
}

function upsertAttention(state: CoreState, item: AttentionItem): CoreState {
  // 削除済みワークスペースへ遅れて届いた要対応は復活させない。
  if (!state.workspaces[item.workspace_id]) return state;
  return { ...state, attentionItems: { ...state.attentionItems, [item.attention_id]: item } };
}

function applyCanvasLayout(state: CoreState, layout: CanvasLayout): CoreState {
  const graph = state.canvasGraphs[layout.workspace_id];
  if (!graph) return state;
  return { ...state, canvasGraphs: { ...state.canvasGraphs, [layout.workspace_id]: { ...graph, layout } } };
}

const STATUS_RANK: Record<AttentionItem["status"], number> = { pending: 0, resolved: 1, dismissed: 1, expired: 1 };

/** `Pending` 優先 → 後続ブロック数の降順 → 作成の古い順 → `attention_id` 順。 */
export function compareAttention(a: AttentionItem, b: AttentionItem): number {
  return (
    STATUS_RANK[a.status] - STATUS_RANK[b.status] ||
    b.blocked_downstream_count - a.blocked_downstream_count ||
    a.created_at_ms - b.created_at_ms ||
    (a.attention_id < b.attention_id ? -1 : a.attention_id > b.attention_id ? 1 : 0)
  );
}

const sortedAttentionCache = new WeakMap<Record<string, AttentionItem>, AttentionItem[]>();

/** 優先度順の要対応一覧。同じ `attentionItems` には同一参照を返す。 */
export function selectSortedAttentionItems(state: CoreState): AttentionItem[] {
  let sorted = sortedAttentionCache.get(state.attentionItems);
  if (!sorted) {
    sorted = Object.values(state.attentionItems).sort(compareAttention);
    sortedAttentionCache.set(state.attentionItems, sorted);
  }
  return sorted;
}

export function selectPendingAttentionCount(state: CoreState): number {
  return Object.values(state.attentionItems).filter((item) => item.status === "pending").length;
}

const ACTIVE_WORKFLOW_STATUSES = new Set<WorkflowRunDetail["status"]>(["running", "waiting_gate"]);

/** 取得済みワークスペース全体で実行中・ゲート待ちのワークフロー数。 */
export function selectActiveWorkflowRunCount(state: CoreState): number {
  return Object.values(state.workflowRunsByWorkspace)
    .flat()
    .filter((run) => ACTIVE_WORKFLOW_STATUSES.has(run.status)).length;
}

function upsertHarness(state: CoreState, workspaceId: string, summary: HarnessSummary): CoreState {
  const list = state.harnessesByWorkspace[workspaceId];
  if (!list) return state;
  const index = list.findIndex((h) => h.name === summary.name);
  const next = index < 0 ? [...list, summary] : list.map((h, i) => (i === index ? summary : h));
  return { ...state, harnessesByWorkspace: { ...state.harnessesByWorkspace, [workspaceId]: next } };
}

function upsertProviderKey(state: CoreState, status: ProviderKeyStatus): CoreState {
  const exists = state.providerKeyStatuses.some((s) => s.provider_id === status.provider_id);
  return {
    ...state,
    providerKeyStatuses: exists
      ? state.providerKeyStatuses.map((s) => (s.provider_id === status.provider_id ? status : s))
      : [...state.providerKeyStatuses, status],
  };
}

function byCreatedDesc(a: WorkflowRunDetail, b: WorkflowRunDetail): number {
  return b.created_at_ms - a.created_at_ms;
}

/** 同じ実行は `updated_at_ms` の新しい方を残す。一覧取得中に届いたイベントを古い一覧で戻さないため。 */
function mergeWorkflowRuns(state: CoreState, workspaceId: string, runs: WorkflowRunDetail[]): CoreState {
  if (!state.workspaces[workspaceId]) return state;
  const merged = new Map((state.workflowRunsByWorkspace[workspaceId] ?? []).map((run) => [run.workflow_run_id, run]));
  for (const run of runs) {
    const current = merged.get(run.workflow_run_id);
    if (!current || current.updated_at_ms <= run.updated_at_ms) merged.set(run.workflow_run_id, run);
  }
  return {
    ...state,
    workflowRunsByWorkspace: { ...state.workflowRunsByWorkspace, [workspaceId]: [...merged.values()].sort(byCreatedDesc) },
  };
}

function isFinitePosition(position: CanvasPosition): boolean {
  return Number.isFinite(position.x) && Number.isFinite(position.y);
}

function upsertPty(state: CoreState, info: PtyInfo): CoreState {
  const previous = state.ptys[info.pty_id];
  return {
    ...state,
    ptys: { ...state.ptys, [info.pty_id]: { info, exited: !info.alive, exitCode: previous?.exitCode } },
  };
}

/**
 * デーモン状態の正規化ストア。React に依存せず、`subscribe` / `getState` を `useSyncExternalStore` へ渡せる。
 *
 * WS 封筒は `seq_id` で冪等に適用する。再接続時は `ReplayCompleted` を受け取るまで
 * `lastConfirmedSeqId` を進めず、リプレイ途中で切断されても同じ地点から再リプレイさせる。
 */
export class CoreStore implements SyncHandler {
  private state = initialState();
  private readonly listeners = new Set<() => void>();
  /** ハイドレーション中に届いた状態変更封筒。完了後に適用する。 */
  private hydrationBuffer: WsServerEnvelope[] | null = null;
  /** 接続ごとの世代番号。切断後に完了した古いハイドレーション結果を破棄する。 */
  private syncGeneration = 0;
  /** `session.events` 取得中のセッションへ届いたイベント。 */
  private readonly pendingAgentEvents = new Map<string, { seqId: number; event: NormalizedAgentEvent }[]>();
  private readonly loadTokens = new Map<string, object>();
  /** ワークスペースごとの最新の `canvas.save_layout` 要求。先行保存の遅延応答で後続保存を上書きしない。 */
  private readonly layoutSaveTokens = new Map<string, object>();
  /** ワークスペースごとの最新の `harness.list` 要求。先行要求の遅延応答で一覧を巻き戻さない。 */
  private readonly harnessListTokens = new Map<string, object>();
  /** リプレイ中にワークスペース定義が消え、完了後に一覧を取り直すワークスペース。 */
  private readonly staleHarnessWorkspaces = new Set<string>();

  constructor(private readonly rpc: RpcCaller) {}

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  getState = (): CoreState => this.state;

  private set(next: CoreState): void {
    if (next === this.state) return;
    this.state = next;
    for (const listener of this.listeners) listener();
  }

  private patch(patch: Partial<CoreState>): void {
    this.set({ ...this.state, ...patch });
  }

  /** ワークスペースと、それに属するセッション・会話・PTY・検索結果・worktree・要対応・Canvas・下書きをまとめて取り除く。 */
  private removeWorkspace(state: CoreState, workspaceId: string): CoreState {
    const workspaceOrder = state.workspaceOrder.filter((id) => id !== workspaceId);
    const sessionIds = new Set(
      Object.values(state.sessions)
        .filter((session) => session.workspace_id === workspaceId)
        .map((session) => session.session_id),
    );
    for (const sessionId of sessionIds) {
      this.loadTokens.delete(sessionId);
      this.pendingAgentEvents.delete(sessionId);
    }
    return {
      ...state,
      workspaces: omit(state.workspaces, workspaceId),
      workspaceOrder,
      worktreesByWorkspace: omit(state.worktreesByWorkspace, workspaceId),
      sessions: omitKeys(state.sessions, sessionIds),
      sessionTurns: omitKeys(state.sessionTurns, sessionIds),
      sessionLoadErrors: omitKeys(state.sessionLoadErrors, sessionIds),
      ptys: Object.fromEntries(Object.entries(state.ptys).filter(([, pty]) => pty.info.workspace_id !== workspaceId)),
      searchResults: state.searchResults.filter((hit) => hit.workspace_id !== workspaceId),
      attentionItems: Object.fromEntries(
        Object.entries(state.attentionItems).filter(([, item]) => item.workspace_id !== workspaceId),
      ),
      canvasGraphs: omit(state.canvasGraphs, workspaceId),
      sessionDrafts: omitKeys(state.sessionDrafts, sessionIds),
      harnessesByWorkspace: omit(state.harnessesByWorkspace, workspaceId),
      workflowRunsByWorkspace: omit(state.workflowRunsByWorkspace, workspaceId),
      activeWorkspaceId: state.activeWorkspaceId === workspaceId ? (workspaceOrder[0] ?? null) : state.activeWorkspaceId,
    };
  }

  // --- SyncHandler -------------------------------------------------------

  resumeSeqId(): number {
    return this.state.lastConfirmedSeqId;
  }

  onEnvelope(envelope: WsServerEnvelope): void {
    const { event } = envelope;
    switch (event.type) {
      case "connected":
        this.handleConnected(event.current_seq_id);
        return;
      case "heartbeat":
        return;
      case "replay_completed":
        if (this.hydrationBuffer || !this.state.hydrated) return;
        this.patch({
          lastConfirmedSeqId: Math.max(this.state.lastConfirmedSeqId, event.up_to_seq_id),
          highestSeenSeqId: Math.max(this.state.highestSeenSeqId, event.up_to_seq_id),
          isReplaying: false,
          connectionStatus: "live",
        });
        for (const workspaceId of this.staleHarnessWorkspaces) void this.loadHarnesses(workspaceId).catch(() => {});
        this.staleHarnessWorkspaces.clear();
        return;
      default:
        if (this.hydrationBuffer) this.hydrationBuffer.push(envelope);
        // 未ハイドレーションの封筒は次回のハイドレーションで取り直すため適用しない。
        else if (this.state.hydrated) this.applyStateEnvelope(envelope);
    }
  }

  onDisconnected(): void {
    this.syncGeneration++;
    this.hydrationBuffer = null;
    this.patch({ connectionStatus: "offline", isReplaying: false });
  }

  onSequenceReset(): void {
    this.patch({ lastConfirmedSeqId: 0, highestSeenSeqId: 0 });
  }

  private handleConnected(currentSeqId: number): void {
    const generation = ++this.syncGeneration;
    const { hydrated, lastConfirmedSeqId, highestSeenSeqId } = this.state;
    // リプレイ途中で適用済みの seq_id より手前に戻っていれば、デーモン再起動で系列が巻き戻っている。
    if (hydrated && lastConfirmedSeqId > 0 && currentSeqId >= highestSeenSeqId) {
      const replaying = currentSeqId > lastConfirmedSeqId;
      this.patch({ isReplaying: replaying, connectionStatus: replaying ? "replaying" : "live", lastError: null });
      return;
    }
    // 初回接続、WebView 再生成、またはデーモン再起動で系列が巻き戻った場合は全量を取り直す。
    void this.hydrate(generation, currentSeqId);
  }

  private async hydrate(generation: number, currentSeqId: number): Promise<void> {
    this.hydrationBuffer = [];
    this.loadTokens.clear();
    this.pendingAgentEvents.clear();
    this.harnessListTokens.clear();
    this.staleHarnessWorkspaces.clear();
    const openSessionIds = Object.keys(this.state.sessionTurns);
    this.patch({
      connectionStatus: "hydrating",
      isReplaying: false,
      lastConfirmedSeqId: 0,
      highestSeenSeqId: 0,
      worktreesByWorkspace: {},
      searchQuery: "",
      searchResults: [],
      canvasGraphs: {},
      harnessesByWorkspace: {},
      providerPresets: [],
      providerKeyStatuses: [],
      providerKeyBackendAvailable: false,
      providerKeyBackendReason: undefined,
      workflowRunsByWorkspace: {},
    });
    try {
      const [workspaceList, driverList, sessionList, ptyList, attentionList] = await Promise.all([
        this.rpc("workspace.list"),
        this.rpc("driver.list"),
        this.rpc("session.list", {}),
        this.rpc("pty.list", {}),
        this.rpc("attention.list", {}),
      ]);
      if (generation !== this.syncGeneration) return;

      const workspaces = Object.fromEntries(workspaceList.workspaces.map((w) => [w.workspace_id, w]));
      const workspaceOrder = workspaceList.workspaces.map((w) => w.workspace_id);
      const active = this.state.activeWorkspaceId;
      const sessions = Object.fromEntries(sessionList.sessions.map((s) => [s.session_id, s]));
      this.set({
        ...this.state,
        workspaces,
        workspaceOrder,
        activeWorkspaceId: active && workspaces[active] ? active : (workspaceOrder[0] ?? null),
        drivers: driverList.drivers,
        sessions,
        sessionTurns: {},
        sessionLoadErrors: {},
        ptys: Object.fromEntries(
          ptyList.ptys.map((p) => [p.pty_id, { info: p, exited: !p.alive, exitCode: this.state.ptys[p.pty_id]?.exitCode }]),
        ),
        attentionItems: Object.fromEntries(
          attentionList.items.filter((item) => workspaces[item.workspace_id]).map((item) => [item.attention_id, item]),
        ),
        sessionDrafts: Object.fromEntries(Object.entries(this.state.sessionDrafts).filter(([id]) => sessions[id])),
        lastConfirmedSeqId: currentSeqId,
        highestSeenSeqId: currentSeqId,
        hydrated: true,
        connectionStatus: "live",
        lastError: null,
      });
      const buffered = this.hydrationBuffer ?? [];
      this.hydrationBuffer = null;
      for (const envelope of buffered) this.applyStateEnvelope(envelope);
      for (const sessionId of openSessionIds) {
        if (sessions[sessionId]) void this.loadSessionEvents(sessionId);
      }
      const activeId = this.state.activeWorkspaceId;
      if (activeId) {
        void this.refreshWorktrees(activeId).catch(() => {});
        void this.refreshWorkflowRuns(activeId).catch(() => {});
      }
    } catch (err) {
      if (generation !== this.syncGeneration) return;
      // 取得できなかった状態の上に差分を積むと不整合になるため、受信済み封筒は破棄して再接続を待つ。
      this.hydrationBuffer = null;
      this.patch({
        hydrated: false,
        connectionStatus: "error",
        lastConfirmedSeqId: 0,
        highestSeenSeqId: 0,
        lastError: errorMessage(err),
      });
    }
  }

  private applyStateEnvelope(envelope: WsServerEnvelope): void {
    if (envelope.seq_id <= this.state.highestSeenSeqId) return;
    const { event } = envelope;
    const before = this.state;
    const next = this.reduce(before, envelope.seq_id, event);
    this.set({
      ...next,
      highestSeenSeqId: envelope.seq_id,
      lastConfirmedSeqId: next.isReplaying ? next.lastConfirmedSeqId : envelope.seq_id,
    });
    // ワークスペース定義が消えると同名の組み込み定義が再び有効になるが、イベントには含まれないため取り直す。
    if (
      event.type === "harness_deleted" &&
      next.harnessesByWorkspace[event.workspace_id]?.length !== before.harnessesByWorkspace[event.workspace_id]?.length
    ) {
      if (next.isReplaying) this.staleHarnessWorkspaces.add(event.workspace_id);
      else void this.loadHarnesses(event.workspace_id).catch(() => {});
    }
  }

  private reduce(state: CoreState, seqId: number, event: DaemonEvent): CoreState {
    switch (event.type) {
      case "workspace_updated":
        return upsertWorkspace(state, event.workspace);
      case "workspace_deleted":
        return this.removeWorkspace(state, event.workspace_id);
      case "session_updated":
        return { ...state, sessions: { ...state.sessions, [event.session.session_id]: event.session } };
      case "attention_created":
      case "attention_updated":
        return upsertAttention(state, event.item);
      case "canvas_layout_updated":
        return applyCanvasLayout(state, event.layout);
      case "pty_updated":
        return upsertPty(state, event.pty);
      case "harness_updated":
        return upsertHarness(state, event.workspace_id, event.summary);
      case "harness_deleted": {
        const list = state.harnessesByWorkspace[event.workspace_id];
        if (!list) return state;
        return {
          ...state,
          harnessesByWorkspace: {
            ...state.harnessesByWorkspace,
            [event.workspace_id]: list.filter((h) => !(h.name === event.name && h.scope === "workspace")),
          },
        };
      }
      case "provider_key_updated":
        return upsertProviderKey(state, event.status);
      case "workflow_run_updated":
        return mergeWorkflowRuns(state, event.run.workspace_id, [event.run]);
      case "pty_exited": {
        const pty = state.ptys[event.pty_id];
        if (!pty) return state;
        return {
          ...state,
          ptys: {
            ...state.ptys,
            [event.pty_id]: { info: { ...pty.info, alive: false }, exited: true, exitCode: event.exit_code },
          },
        };
      }
      case "agent_event": {
        const timeline = state.sessionTurns[event.session_id];
        if (!timeline) return state;
        if (!timeline.loaded) {
          this.pendingAgentEvents.get(event.session_id)?.push({ seqId, event: event.event });
          return state;
        }
        if (seqId <= timeline.lastSeqId) return state;
        return {
          ...state,
          sessionTurns: { ...state.sessionTurns, [event.session_id]: applyAgentEvent(timeline, seqId, event.event) },
        };
      }
      default:
        return state;
    }
  }

  // --- セッション履歴 ---------------------------------------------------------

  /** 未取得のセッションだけ `session.events` から会話を再構築する。 */
  ensureSessionEvents(sessionId: string): Promise<void> {
    if (!this.state.sessions[sessionId]) return Promise.resolve();
    if (this.state.sessionTurns[sessionId]) return Promise.resolve();
    return this.loadSessionEvents(sessionId);
  }

  private async loadSessionEvents(sessionId: string): Promise<void> {
    const token = {};
    this.loadTokens.set(sessionId, token);
    this.pendingAgentEvents.set(sessionId, []);
    this.patch({
      sessionTurns: { ...this.state.sessionTurns, [sessionId]: emptyTimeline() },
      sessionLoadErrors: omit(this.state.sessionLoadErrors, sessionId),
    });
    try {
      let timeline = emptyTimeline();
      for (;;) {
        const page = await this.rpc("session.events", {
          session_id: sessionId,
          ...(timeline.lastSeqId > 0 ? { after_seq_id: timeline.lastSeqId } : {}),
          limit: EVENTS_PAGE_LIMIT,
        });
        if (this.loadTokens.get(sessionId) !== token) return;
        for (const persisted of page.events) {
          if (persisted.seq_id > timeline.lastSeqId) {
            timeline = applyAgentEvent(timeline, persisted.seq_id, persisted.event);
          }
        }
        if (!page.has_more || page.events.length === 0) break;
      }
      for (const pending of this.pendingAgentEvents.get(sessionId) ?? []) {
        if (pending.seqId > timeline.lastSeqId) timeline = applyAgentEvent(timeline, pending.seqId, pending.event);
      }
      this.patch({ sessionTurns: { ...this.state.sessionTurns, [sessionId]: { ...timeline, loaded: true } } });
    } catch (err) {
      if (this.loadTokens.get(sessionId) !== token) return;
      this.patch({
        sessionTurns: omit(this.state.sessionTurns, sessionId),
        sessionLoadErrors: { ...this.state.sessionLoadErrors, [sessionId]: errorMessage(err) },
      });
    } finally {
      if (this.loadTokens.get(sessionId) === token) {
        this.loadTokens.delete(sessionId);
        this.pendingAgentEvents.delete(sessionId);
      }
    }
  }

  // --- 操作 -------------------------------------------------------------------

  setActiveView(view: ActiveView): void {
    if (this.state.activeView !== view) this.patch({ activeView: view });
  }

  /** 空文字の下書きは保持しない。 */
  setSessionDraft(sessionId: string, draft: string): void {
    if ((this.state.sessionDrafts[sessionId] ?? "") === draft) return;
    this.patch({
      sessionDrafts: draft ? { ...this.state.sessionDrafts, [sessionId]: draft } : omit(this.state.sessionDrafts, sessionId),
    });
  }

  setActiveWorkspace(workspaceId: string): void {
    if (!this.state.workspaces[workspaceId]) return;
    this.patch({ activeWorkspaceId: workspaceId });
    void this.refreshWorktrees(workspaceId).catch(() => {});
    void this.refreshWorkflowRuns(workspaceId).catch(() => {});
  }

  async createWorkspace(params: WorkspaceCreateParams): Promise<WorkspaceRecord> {
    const workspace = await this.rpc("workspace.create", params);
    this.set({ ...upsertWorkspace(this.state, workspace), activeWorkspaceId: workspace.workspace_id });
    void this.refreshWorktrees(workspace.workspace_id).catch(() => {});
    return workspace;
  }

  async deleteWorkspace(workspaceId: string): Promise<void> {
    await this.rpc("workspace.delete", { workspace_id: workspaceId });
    if (this.state.workspaces[workspaceId]) this.set(this.removeWorkspace(this.state, workspaceId));
  }

  /** 削除済みワークスペースには送らない。再マウント時の復元に使うため、RPC 完了を待たずメモリへ反映する。 */
  async saveLayout(workspaceId: string, dockLayoutJson: string): Promise<void> {
    const workspace = this.state.workspaces[workspaceId];
    if (!workspace) return;
    this.patch({
      workspaces: { ...this.state.workspaces, [workspaceId]: { ...workspace, dock_layout_json: dockLayoutJson } },
    });
    await this.rpc("workspace.update_layout", { workspace_id: workspaceId, dock_layout_json: dockLayoutJson });
  }

  async refreshWorktrees(workspaceId: string): Promise<void> {
    const workspace = this.state.workspaces[workspaceId];
    if (!workspace?.is_git_repo) return;
    const { worktrees } = await this.rpc("worktree.list", { workspace_id: workspaceId });
    if (!this.state.workspaces[workspaceId]) return;
    this.patch({ worktreesByWorkspace: { ...this.state.worktreesByWorkspace, [workspaceId]: worktrees } });
  }

  async createWorktree(params: WorktreeCreateParams): Promise<void> {
    await this.rpc("worktree.create", params);
    await this.refreshWorktrees(params.workspace_id);
  }

  async removeWorktree(workspaceId: string, worktreePath: string): Promise<void> {
    await this.rpc("worktree.remove", { workspace_id: workspaceId, worktree_path: worktreePath, force: false });
    await this.refreshWorktrees(workspaceId);
  }

  async createSession(params: SessionCreateParams): Promise<SessionSummary> {
    const session = await this.rpc("session.create", params);
    this.patch({ sessions: { ...this.state.sessions, [session.session_id]: session } });
    return session;
  }

  async sendTurn(sessionId: string, prompt: string): Promise<void> {
    await this.rpc("session.send_turn", { session_id: sessionId, prompt });
  }

  async cancelTurn(sessionId: string): Promise<void> {
    await this.rpc("session.cancel_turn", { session_id: sessionId });
  }

  async stopSession(sessionId: string): Promise<void> {
    await this.rpc("session.stop", { session_id: sessionId });
  }

  async search(query: string): Promise<void> {
    const trimmed = query.trim();
    if (!trimmed) {
      this.patch({ searchQuery: "", searchResults: [] });
      return;
    }
    const { hits } = await this.rpc("session.search", { query: trimmed, limit: 50 });
    this.patch({ searchQuery: trimmed, searchResults: hits });
  }

  async resolveAttention(attentionId: string, decision: AttentionDecision): Promise<AttentionItem> {
    const { item } = await this.rpc("attention.resolve", { attention_id: attentionId, decision });
    this.set(upsertAttention(this.state, item));
    return item;
  }

  async dismissAttention(attentionId: string, reason?: string): Promise<AttentionItem> {
    const { item } = await this.rpc("attention.dismiss", {
      attention_id: attentionId,
      ...(reason ? { reason } : {}),
    });
    this.set(upsertAttention(this.state, item));
    return item;
  }

  async loadCanvasGraph(workspaceId: string): Promise<void> {
    const graph = await this.rpc("canvas.get_graph", { workspace_id: workspaceId });
    if (!this.state.workspaces[workspaceId]) return;
    this.patch({ canvasGraphs: { ...this.state.canvasGraphs, [workspaceId]: graph } });
  }

  /**
   * 有限値の座標と `zoom > 0` のビューポートだけを保存する。削除済みワークスペースには送らない。
   * 再マウント時の復元に使うため、RPC 完了を待たずメモリへ反映する。
   */
  async saveCanvasLayout(
    workspaceId: string,
    positions: Record<string, CanvasPosition>,
    viewport?: CanvasViewport,
  ): Promise<void> {
    if (!this.state.workspaces[workspaceId]) return;
    const validPositions = Object.fromEntries(
      Object.entries(positions)
        .filter(([, position]) => isFinitePosition(position))
        .map(([id, { x, y }]) => [id, { x, y }]),
    );
    const validViewport =
      viewport && isFinitePosition(viewport) && Number.isFinite(viewport.zoom) && viewport.zoom > 0
        ? { x: viewport.x, y: viewport.y, zoom: viewport.zoom }
        : undefined;
    const graph = this.state.canvasGraphs[workspaceId];
    if (graph) {
      const layout: CanvasLayout = {
        workspace_id: workspaceId,
        positions: validPositions,
        viewport: validViewport ?? graph.layout?.viewport,
        updated_at_ms: graph.layout?.updated_at_ms ?? 0,
      };
      this.set(applyCanvasLayout(this.state, layout));
    }
    const token = {};
    this.layoutSaveTokens.set(workspaceId, token);
    try {
      const result = await this.rpc("canvas.save_layout", {
        workspace_id: workspaceId,
        positions: validPositions,
        ...(validViewport ? { viewport: validViewport } : {}),
      });
      if (this.layoutSaveTokens.get(workspaceId) === token) this.set(applyCanvasLayout(this.state, result.layout));
    } finally {
      if (this.layoutSaveTokens.get(workspaceId) === token) this.layoutSaveTokens.delete(workspaceId);
    }
  }

  loadWorktreeDiff(params: WorktreeDiffParams): Promise<WorktreeDiffResult> {
    return this.rpc("worktree.diff", params);
  }

  async createPty(params: PtyCreateParams): Promise<PtyInfo> {
    const pty = await this.rpc("pty.create", params);
    this.set(upsertPty(this.state, pty));
    return pty;
  }

  async killPty(ptyId: string): Promise<void> {
    await this.rpc("pty.kill", { pty_id: ptyId });
  }

  // --- ハーネス・プロバイダキー・ワークフロー --------------------------------------

  async loadHarnesses(workspaceId: string): Promise<void> {
    const token = {};
    const generation = this.syncGeneration;
    this.harnessListTokens.set(workspaceId, token);
    const { harnesses, providers } = await this.rpc("harness.list", { workspace_id: workspaceId });
    if (this.harnessListTokens.get(workspaceId) !== token || generation !== this.syncGeneration) return;
    this.harnessListTokens.delete(workspaceId);
    if (!this.state.workspaces[workspaceId]) return;
    this.patch({
      harnessesByWorkspace: { ...this.state.harnessesByWorkspace, [workspaceId]: harnesses },
      providerPresets: providers,
    });
  }

  loadHarness(workspaceId: string, name: string) {
    return this.rpc("harness.get", { workspace_id: workspaceId, name });
  }

  /** `validate_only` の検証結果はストアへ反映しない。 */
  async saveHarness(params: HarnessSaveParams): Promise<HarnessSaveResult> {
    const result = await this.rpc("harness.save", params);
    if (!params.validate_only) this.set(upsertHarness(this.state, params.workspace_id, result.summary));
    return result;
  }

  /** ワークスペース上書きを消すと同名の組み込み定義が再び有効になるため、一覧を取り直す。 */
  async deleteHarness(params: HarnessDeleteParams): Promise<void> {
    await this.rpc("harness.delete", params);
    await this.loadHarnesses(params.workspace_id);
  }

  inspectPrompt(params: HarnessInspectPromptParams): Promise<HarnessInspectPromptResult> {
    return this.rpc("harness.inspect_prompt", params);
  }

  async loadProviderKeys(): Promise<void> {
    const { providers, backend_available, backend_reason } = await this.rpc("secret.list_provider_keys", {});
    this.patch({
      providerKeyStatuses: providers,
      providerKeyBackendAvailable: backend_available,
      providerKeyBackendReason: backend_reason,
    });
  }

  /** キーはストアに保持せず、そのままデーモンへ渡す。 */
  async setProviderKey(providerId: string, apiKey: string): Promise<void> {
    const { status } = await this.rpc("secret.set_provider_key", { provider_id: providerId, api_key: apiKey });
    this.set(upsertProviderKey(this.state, status));
  }

  async deleteProviderKey(providerId: string): Promise<void> {
    const { status } = await this.rpc("secret.delete_provider_key", { provider_id: providerId });
    this.set(upsertProviderKey(this.state, status));
  }

  async refreshWorkflowRuns(workspaceId: string): Promise<void> {
    const { runs } = await this.rpc("workflow.list", { workspace_id: workspaceId, limit: 50 });
    this.set(mergeWorkflowRuns(this.state, workspaceId, runs));
  }

  async runWorkflow(params: WorkflowRunParams): Promise<WorkflowRunDetail> {
    const { run } = await this.rpc("workflow.run", params);
    this.set(mergeWorkflowRuns(this.state, run.workspace_id, [run]));
    return run;
  }

  async cancelWorkflow(workflowRunId: string): Promise<void> {
    const { run } = await this.rpc("workflow.cancel", { workflow_run_id: workflowRunId });
    this.set(mergeWorkflowRuns(this.state, run.workspace_id, [run]));
  }
}
