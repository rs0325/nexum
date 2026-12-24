import type {
  AttentionDecision,
  AttentionItem,
  CanvasGetGraphResult,
  CanvasLayout,
  CanvasPosition,
  CanvasViewport,
  CloudPresetDescriptor,
  DaemonEvent,
  DbClassifySqlParams,
  DbInspectSchemaParams,
  DbProfileCreateParams,
  DbProfileRecord,
  DbQueryParams,
  DriverDescriptor,
  HarnessDeleteParams,
  HarnessInspectPromptParams,
  HarnessInspectPromptResult,
  HarnessSaveParams,
  HarnessSaveResult,
  HarnessSummary,
  ImportDiscoverParams,
  ImportExecuteParams,
  ImportExecuteResult,
  ImportPreviewParams,
  LeaseAcquireParams,
  LeaseAcquireResult,
  LeaseQueueSnapshot,
  LeaseRecord,
  LeaseState,
  LeaseToken,
  NormalizedAgentEvent,
  PasskeyDeviceRecord,
  PeerAttentionRecord,
  PeerGroupCreateInviteParams,
  PeerGroupCreateInviteResult,
  PeerGroupCreateParams,
  PeerGroupJoinParams,
  PeerGroupLeaveResult,
  PeerGroupStatusResult,
  PeerGroupUpdateSettingsParams,
  PeerSessionRecord,
  PeerWorkspaceRecord,
  ProjectCreateParams,
  ProjectRecord,
  ProjectUpdateParams,
  PromptAttachmentInput,
  ProviderCliUpdateResult,
  ProviderConnectionTestResult,
  ProviderConnectionUpdateParams,
  ProviderConnectionView,
  ProviderKeyStatus,
  ProviderPresetDescriptor,
  PtyCreateParams,
  PtyInfo,
  PushSubscribeParams,
  PushSubscriptionSummary,
  PushUnsubscribeParams,
  PushWebhookUpsertParams,
  RemoteAuditListParams,
  RemoteAuditLog,
  RemoteTargetCreateParams,
  RemoteTargetRecord,
  RemoteTargetTestParams,
  SessionCreateParams,
  SessionOrderEntry,
  SessionForkParams,
  SessionReorderParams,
  SessionSearchHit,
  SessionSendTurnParams,
  SessionSteerParams,
  SessionSteerResult,
  SessionSummary,
  SessionUpdateParams,
  SftpListDirParams,
  SftpMkdirParams,
  SftpReadFileParams,
  SftpRemoveParams,
  SftpRenameParams,
  SftpWriteFileParams,
  WorkflowRunDetail,
  WorkflowRunParams,
  WorkspaceCreateParams,
  WorkspaceRebindParams,
  WorkspaceRecord,
  WorkspaceUpdateParams,
  WorktreeCreateParams,
  WorktreeDiffParams,
  WorktreeDiffResult,
  WorktreeInfo,
  WsServerEnvelope,
} from "@nexum/rpc-types";
import brand from "virtual:nexum-brand";
import type { PromptQueueRunner } from "../composer/promptQueueRunner";
import type { RpcCaller, SyncHandler } from "../daemon-client";
import { formatUserErrorMessage } from "../errors/formatUserError";
import {
  applyAgentEvent,
  applyAgentEventsBatch,
  emptyTimeline,
  prependTimeline,
  type BatchAgentEvent,
  type SessionTimeline,
} from "./timeline";

/**
 * `offline`: WS 未接続 / `hydrating`: 初期取得中 / `replaying`: `last_seq_id` 以降のリプレイ受信中 /
 * `live`: 同期済み / `error`: ハイドレーション失敗（再接続で取り直す）。
 */
export type SyncStatus = "offline" | "hydrating" | "replaying" | "live" | "error";

/** トップバーで即時切替する 3 ビューと、ヘッダーの起動ボタンから開く Harness Studio。 */
export type ActiveView = "dock" | "canvas" | "inbox";

/** 左サイドバーのグループ単位。 */
export type SidebarGroupMode = "workspace" | "project";

/** 推論中に送信され、現行ターン終了後に送る待機プロンプト。 */
export interface QueuedPromptItem {
  id: string;
  prompt: string;
  attachments?: PromptAttachmentInput[];
  reasoningEffort?: string;
  createdAtMs: number;
}

/** `session.send_turn` を要求し、実ターンのイベントがまだ届いていない送信。 */
export interface PendingTurnSend {
  readonly tempTurnId: string;
  readonly prompt: string;
  readonly attachments: readonly PromptAttachmentInput[];
  readonly startedAtMs: number;
}

/** リプレイ・ハイドレーション補完を除く、受信時点で新しい状態変更イベントの購読者。 */
export type LiveEventListener = (event: DaemonEvent, seqId: number) => void;

export interface PtyView {
  info: PtyInfo;
  exited: boolean;
  exitCode?: number;
}

export interface CoreState {
  workspaces: Record<string, WorkspaceRecord>;
  workspaceOrder: string[];
  activeWorkspaceId: string | null;
  /** `sort_order` 順の論理プロジェクト。 */
  projects: ProjectRecord[];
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
  /** バックグラウンドで応答完了し、まだ確認されていないセッション（`session_id -> completedAtMs`）。 */
  unreadReplySessions: Record<string, number>;
  /** `canvas.get_graph` を取得したワークスペースだけを保持する。 */
  canvasGraphs: Record<string, CanvasGetGraphResult>;
  /** セッションごとの未送信プロンプト。ビュー切替やパネル再配置でも入力を失わない。 */
  sessionDrafts: Record<string, string>;
  /** セッションごとの推論中待機キュー。先頭から順に送る。 */
  queuedPrompts: Record<string, QueuedPromptItem[]>;
  /** エラーや手動キャンセル後に自動送出を一時停止しているセッション。 */
  pausedQueueSessions: Record<string, true>;
  /** 待機キュー自動送出時の非 conflict エラー通知（セッション単位）。 */
  queueErrors: Record<string, string>;
  /** セッションごとの送信中ターン。実ターンのイベント到着か送信要求の完了で消える。 */
  pendingSends: Record<string, PendingTurnSend>;
  sidebarGroupMode: SidebarGroupMode;
  /** `harness.list` を取得したワークスペースだけを保持する。 */
  harnessesByWorkspace: Record<string, HarnessSummary[]>;
  providerPresets: ProviderPresetDescriptor[];
  providerKeyStatuses: ProviderKeyStatus[];
  /** OS キーリングが利用可能か。`secret.list_provider_keys` の取得前は `false`。 */
  providerKeyBackendAvailable: boolean;
  providerKeyBackendReason?: string;
  /** `provider.connections.*` で取得したプロバイダー接続のライブ検査結果。 */
  providerConnections: ProviderConnectionView[];
  providerConnectionsCheckedAtMs: number | null;
  /** 一度でも取得を試みたか（失敗時も `true`）。 */
  providerConnectionsLoaded: boolean;
  providerConnectionsLoading: boolean;
  /** `workflow.list` の取得結果と以降の `workflow_run_updated`。作成の新しい順。 */
  workflowRunsByWorkspace: Record<string, WorkflowRunDetail[]>;
  /** `remote.preset.list` の取得結果。 */
  cloudPresets: CloudPresetDescriptor[];
  /** `remote.target.list` で取得したグローバル・ワークスペース限定のリモートターゲット。 */
  remoteTargets: RemoteTargetRecord[];
  /** 稼働中・待機中のリースと、終了済みリースの直近 `ENDED_LEASE_LIMIT` 件。 */
  leases: LeaseRecord[];
  /** `leaseQueueKey(target_id, os_user)` ごとの待機列スナップショット。 */
  leaseQueuesByKey: Record<string, LeaseQueueSnapshot>;
  /** マスク済み監査ログ。作成の新しい順に最大 `REMOTE_AUDIT_LIMIT` 件。 */
  remoteAuditLogs: RemoteAuditLog[];
  /** `db.profile.list` を取得したワークスペースだけを保持する。 */
  dbProfilesByWorkspace: Record<string, DbProfileRecord[]>;
  /** `remote_access.device.list` で取得した未失効の Passkey 端末。 */
  remoteDevices: PasskeyDeviceRecord[];
  /** 遠隔セッションで接続中の自端末。Loopback 接続では `undefined`。 */
  currentDeviceId?: string;
  /** `push.subscription.list` で取得した Web Push 購読。 */
  pushSubscriptions: PushSubscriptionSummary[];
  /** `peer_group.status` の最新スナップショット。未対応デーモンでは `null`。 */
  peerGroup: PeerGroupStatusResult | null;
  /** スコープ付き `workspace_id` ごとのピアワークスペース。 */
  peerWorkspaces: Record<string, PeerWorkspaceRecord>;
  /** スコープ付き `session_id` ごとのピアセッション。 */
  peerSessions: Record<string, PeerSessionRecord>;
  /** `peer_id` ごとのピアで利用可能なドライバー。 */
  peerDriversByPeer: Record<string, DriverDescriptor[]>;
  /** `peer_id` ごとのピアで同期されたプロバイダー接続一覧。 */
  peerProvidersByPeer: Record<string, ProviderConnectionView[]>;
  /** スコープ付き `attention_id` ごとのピア要対応。 */
  peerAttentions: Record<string, PeerAttentionRecord>;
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

const EVENTS_PAGE_LIMIT = 2000;
const INITIAL_TAIL_ITEMS = 24;
export const REMOTE_AUDIT_LIMIT = 500;
const ENDED_LEASE_LIMIT = 100;
const ENDED_LEASE_STATES = new Set<LeaseState>(["expired", "released", "revoked"]);

export function leaseQueueKey(targetId: string, osUser: string): string {
  return `${targetId}::${osUser}`;
}

export function isLeaseEnded(lease: LeaseRecord): boolean {
  return ENDED_LEASE_STATES.has(lease.state);
}

/** フェンシングトークンを持てる（保持中の）リース。 */
export function isLeaseHeld(lease: LeaseRecord): boolean {
  return lease.state === "active" || lease.state === "grace_period";
}

export function leaseToken(lease: LeaseRecord): LeaseToken {
  return { lease_id: lease.lease_id, lease_epoch: lease.lease_epoch };
}

const SIDEBAR_GROUP_MODE_KEY = `${brand.cliName}.sidebarGroupMode`;

function storedSidebarGroupMode(): SidebarGroupMode {
  try {
    return localStorage.getItem(SIDEBAR_GROUP_MODE_KEY) === "project" ? "project" : "workspace";
  } catch {
    return "workspace";
  }
}

function initialState(): CoreState {
  return {
    workspaces: {},
    workspaceOrder: [],
    activeWorkspaceId: null,
    projects: [],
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
    unreadReplySessions: {},
    canvasGraphs: {},
    sessionDrafts: {},
    queuedPrompts: {},
    pausedQueueSessions: {},
    queueErrors: {},
    pendingSends: {},
    sidebarGroupMode: storedSidebarGroupMode(),
    harnessesByWorkspace: {},
    providerPresets: [],
    providerKeyStatuses: [],
    providerKeyBackendAvailable: false,
    providerConnections: [],
    providerConnectionsCheckedAtMs: null,
    providerConnectionsLoaded: false,
    providerConnectionsLoading: false,
    workflowRunsByWorkspace: {},
    ...emptyRemoteState(),
    ...emptyPeerState(),
    lastConfirmedSeqId: 0,
    highestSeenSeqId: 0,
    isReplaying: false,
    hydrated: false,
    connectionStatus: "offline",
    lastError: null,
  };
}

function emptyRemoteState(): Pick<
  CoreState,
  | "cloudPresets"
  | "remoteTargets"
  | "leases"
  | "leaseQueuesByKey"
  | "remoteAuditLogs"
  | "dbProfilesByWorkspace"
  | "remoteDevices"
  | "currentDeviceId"
  | "pushSubscriptions"
> {
  return {
    remoteDevices: [],
    currentDeviceId: undefined,
    pushSubscriptions: [],
    cloudPresets: [],
    remoteTargets: [],
    leases: [],
    leaseQueuesByKey: {},
    remoteAuditLogs: [],
    dbProfilesByWorkspace: {},
  };
}

function emptyPeerState(): Pick<
  CoreState,
  "peerGroup" | "peerWorkspaces" | "peerSessions" | "peerDriversByPeer" | "peerProvidersByPeer" | "peerAttentions"
> {
  return {
    peerGroup: null,
    peerWorkspaces: {},
    peerSessions: {},
    peerDriversByPeer: {},
    peerProvidersByPeer: {},
    peerAttentions: {},
  };
}

export const PEER_ID_PREFIX = "peer::";
/** ピア上の Scratch（ワークスペースなし）セッション作成時に `workspace_id` の生 ID として渡す。 */
export const PEER_SCRATCH_WORKSPACE_SENTINEL = "__scratch__";
const PEER_ID_PATTERN = /^[A-Za-z0-9_-]{1,64}$/;
const INVALID_RAW_ID_PATTERN = /[\s\p{Cc}]/u;

export function formatPeerScopedId(peerId: string, rawId: string): string {
  return `${PEER_ID_PREFIX}${peerId}::${rawId}`;
}

/** `peer::<peer_id>::<raw_id>` を Rust 側と同じ規則で厳格に分解する。不正なら `null`。 */
export function parsePeerScopedId(id: string): { peerId: string; rawId: string } | null {
  if (!id.startsWith(PEER_ID_PREFIX)) return null;
  const rest = id.slice(PEER_ID_PREFIX.length);
  const separator = rest.indexOf("::");
  if (separator < 0) return null;
  const peerId = rest.slice(0, separator);
  const rawId = rest.slice(separator + 2);
  if (
    !PEER_ID_PATTERN.test(peerId) ||
    !rawId ||
    rawId.startsWith(PEER_ID_PREFIX) ||
    INVALID_RAW_ID_PATTERN.test(rawId)
  ) {
    return null;
  }
  return { peerId, rawId };
}

export function isPeerScopedId(id: string | null | undefined): boolean {
  return !!id && parsePeerScopedId(id) !== null;
}

type PeerRecords = Pick<CoreState, "peerWorkspaces" | "peerSessions" | "peerAttentions">;

/** ピア記録を差し替え、`peerGroup` 側の一覧も同じ内容に揃える。 */
function setPeerRecords(state: CoreState, records: Partial<PeerRecords>): CoreState {
  const next = { ...state, ...records };
  if (!next.peerGroup) return next;
  return {
    ...next,
    peerGroup: {
      ...next.peerGroup,
      peer_workspaces: Object.values(next.peerWorkspaces),
      peer_sessions: Object.values(next.peerSessions),
      peer_attentions: Object.values(next.peerAttentions),
    },
  };
}

function keepPeers<T extends { peer_id: string }>(
  records: Iterable<T>,
  key: (record: T) => string,
  peers: ReadonlySet<string>,
): Record<string, T> {
  return Object.fromEntries([...records].filter((r) => peers.has(r.peer_id)).map((r) => [key(r), r]));
}

/**
 * 状態スナップショットからピア状態を組み直す。グループ未参加なら記録を空にし、
 * 自端末・失効済みメンバーに属する記録は取り除く。
 */
function applyPeerGroupStatus(state: CoreState, status: PeerGroupStatusResult): CoreState {
  const members = status.group ? status.members.filter((m) => !m.is_self && m.status !== "revoked") : [];
  const peers = new Set(members.map((m) => m.peer_id));
  const providersByPeer = status.peer_provider_connections;
  const peerProvidersByPeer: Record<string, ProviderConnectionView[]> = {};
  if (providersByPeer) {
    for (const m of members) {
      if (m.status === "online" && providersByPeer[m.peer_id]) {
        peerProvidersByPeer[m.peer_id] = providersByPeer[m.peer_id];
      }
    }
  }
  return setPeerRecords(
    {
      ...state,
      peerGroup: status,
      peerDriversByPeer: Object.fromEntries(members.map((m) => [m.peer_id, m.drivers])),
      peerProvidersByPeer,
    },
    {
      peerWorkspaces: keepPeers(status.peer_workspaces, (r) => r.workspace.workspace_id, peers),
      peerSessions: keepPeers(status.peer_sessions, (r) => r.session.session_id, peers),
      peerAttentions: keepPeers(status.peer_attentions, (r) => r.item.attention_id, peers),
    },
  );
}

function peerDisplayName(state: CoreState, peerId: string): string {
  return state.peerGroup?.members.find((m) => m.peer_id === peerId)?.display_name ?? peerId;
}

/** 参加中グループの、自端末でも失効済みでもないメンバーか。 */
function isActiveRemotePeer(state: CoreState, peerId: string): boolean {
  return Boolean(
    state.peerGroup?.group &&
      state.peerGroup.members.some((m) => m.peer_id === peerId && !m.is_self && m.status !== "revoked"),
  );
}

function resolvePeerTarget(
  state: CoreState,
  scopedId: string,
  existingName?: string,
  peerName?: string,
): { peer_id: string; peer_name: string } | null {
  const parsed = parsePeerScopedId(scopedId);
  if (!parsed || !isActiveRemotePeer(state, parsed.peerId)) return null;
  return { peer_id: parsed.peerId, peer_name: peerName ?? existingName ?? peerDisplayName(state, parsed.peerId) };
}

function upsertPeerSession(state: CoreState, session: SessionSummary, peerName?: string): CoreState {
  const target = resolvePeerTarget(state, session.session_id, state.peerSessions[session.session_id]?.peer_name, peerName);
  if (!target) return state;
  return setPeerRecords(state, { peerSessions: { ...state.peerSessions, [session.session_id]: { ...target, session } } });
}

function upsertPeerAttention(state: CoreState, item: AttentionItem, peerName?: string): CoreState {
  const target = resolvePeerTarget(state, item.attention_id, state.peerAttentions[item.attention_id]?.peer_name, peerName);
  if (!target) return state;
  return setPeerRecords(state, { peerAttentions: { ...state.peerAttentions, [item.attention_id]: { ...target, item } } });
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
  if (isPeerScopedId(item.attention_id)) return upsertPeerAttention(state, item);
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

const sortedAttentionCache = new WeakMap<
  Record<string, AttentionItem>,
  WeakMap<Record<string, PeerAttentionRecord>, AttentionItem[]>
>();

/** ローカルとピアを合わせた優先度順の要対応一覧。同じ `attentionItems` / `peerAttentions` には同一参照を返す。 */
export function selectSortedAttentionItems(state: CoreState): AttentionItem[] {
  let byPeer = sortedAttentionCache.get(state.attentionItems);
  if (!byPeer) {
    byPeer = new WeakMap();
    sortedAttentionCache.set(state.attentionItems, byPeer);
  }
  let sorted = byPeer.get(state.peerAttentions);
  if (!sorted) {
    sorted = [
      ...Object.values(state.attentionItems),
      ...Object.values(state.peerAttentions).map((record) => record.item),
    ].sort(compareAttention);
    byPeer.set(state.peerAttentions, sorted);
  }
  return sorted;
}

/** 未処理の要対応と返答待ちセッションの合計。両方に該当するセッションは要対応だけを数える。 */
export function selectPendingAttentionCount(state: CoreState): number {
  const pending = selectSortedAttentionItems(state).filter((item) => item.status === "pending");
  const attentionSessions = new Set(pending.map((item) => item.session_id));
  return pending.length + Object.keys(state.unreadReplySessions).filter((id) => !attentionSessions.has(id)).length;
}

export function selectAnySession(state: CoreState, sessionId: string): SessionSummary | undefined {
  return state.sessions[sessionId] ?? state.peerSessions[sessionId]?.session;
}

export function selectAnyWorkspace(state: CoreState, workspaceId: string): WorkspaceRecord | undefined {
  return state.workspaces[workspaceId] ?? state.peerWorkspaces[workspaceId]?.workspace;
}

/** ピアセッションなら実行元 PC を返す。ローカルセッションは `null`。 */
export function selectSessionPeer(state: CoreState, sessionId: string): { peerId: string; peerName: string } | null {
  const record = state.peerSessions[sessionId];
  return record ? { peerId: record.peer_id, peerName: record.peer_name } : null;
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

/**
 * 同じリースは `updated_at_ms` の新しい方を残す。`replaceable` を渡すと、そこに含まれる稼働中リースのうち
 * 一覧に無いものを取り除く。終了済みリースは新しい順に `ENDED_LEASE_LIMIT` 件だけ残す。
 */
function mergeLeases(state: CoreState, incoming: LeaseRecord[], replaceable?: ReadonlySet<string>): CoreState {
  const merged = new Map(
    state.leases
      .filter((lease) => !replaceable?.has(lease.lease_id) || isLeaseEnded(lease))
      .map((lease) => [lease.lease_id, lease]),
  );
  const previous = new Map(state.leases.map((lease) => [lease.lease_id, lease]));
  for (const lease of incoming) {
    const current = previous.get(lease.lease_id);
    merged.set(lease.lease_id, current && current.updated_at_ms > lease.updated_at_ms ? current : lease);
  }
  const all = [...merged.values()];
  const ended = all
    .filter(isLeaseEnded)
    .sort((a, b) => b.updated_at_ms - a.updated_at_ms)
    .slice(0, ENDED_LEASE_LIMIT);
  return { ...state, leases: [...all.filter((lease) => !isLeaseEnded(lease)), ...ended] };
}

function upsertRemoteTarget(state: CoreState, target: RemoteTargetRecord): CoreState {
  // 削除済みワークスペースへ遅れて届いたターゲットは復活させない。
  if (target.workspace_id && !state.workspaces[target.workspace_id]) return state;
  const current = state.remoteTargets.find((t) => t.target_id === target.target_id);
  if (current && current.updated_at_ms > target.updated_at_ms) return state;
  return {
    ...state,
    remoteTargets: current
      ? state.remoteTargets.map((t) => (t.target_id === target.target_id ? target : t))
      : [...state.remoteTargets, target],
  };
}

/** ターゲットと、そのリース・待機列を取り除く。監査ログは履歴として残す。 */
function removeRemoteTargets(state: CoreState, targetIds: Set<string>): CoreState {
  if (targetIds.size === 0) return state;
  return {
    ...state,
    remoteTargets: state.remoteTargets.filter((t) => !targetIds.has(t.target_id)),
    leases: state.leases.filter((lease) => !targetIds.has(lease.key.target_id)),
    leaseQueuesByKey: Object.fromEntries(
      Object.entries(state.leaseQueuesByKey).filter(([, queue]) => !targetIds.has(queue.target_id)),
    ),
  };
}

function mergeAuditLogs(state: CoreState, entries: RemoteAuditLog[]): CoreState {
  const merged = new Map(state.remoteAuditLogs.map((entry) => [entry.audit_id, entry]));
  for (const entry of entries) merged.set(entry.audit_id, entry);
  return {
    ...state,
    remoteAuditLogs: [...merged.values()]
      .sort((a, b) => b.created_at_ms - a.created_at_ms)
      .slice(0, REMOTE_AUDIT_LIMIT),
  };
}

function upsertDbProfile(state: CoreState, profile: DbProfileRecord): CoreState {
  const list = state.dbProfilesByWorkspace[profile.workspace_id];
  if (!list || !state.workspaces[profile.workspace_id]) return state;
  const exists = list.some((p) => p.profile_id === profile.profile_id);
  return {
    ...state,
    dbProfilesByWorkspace: {
      ...state.dbProfilesByWorkspace,
      [profile.workspace_id]: exists
        ? list.map((p) => (p.profile_id === profile.profile_id ? profile : p))
        : [...list, profile],
    },
  };
}

function removeDbProfile(state: CoreState, workspaceId: string, profileId: string): CoreState {
  const list = state.dbProfilesByWorkspace[workspaceId];
  if (!list) return state;
  return {
    ...state,
    dbProfilesByWorkspace: {
      ...state.dbProfilesByWorkspace,
      [workspaceId]: list.filter((p) => p.profile_id !== profileId),
    },
  };
}

function upsertSession(state: CoreState, session: SessionSummary): CoreState {
  if (isPeerScopedId(session.session_id)) return upsertPeerSession(state, session);
  // 削除済みワークスペースへ遅れて届いたセッションは復活させない。
  if (!state.workspaces[session.workspace_id]) return state;
  return { ...state, sessions: { ...state.sessions, [session.session_id]: session } };
}

function bySortOrder<T extends { sort_order: number }>(a: T, b: T): number {
  return a.sort_order - b.sort_order;
}

function upsertProject(state: CoreState, project: ProjectRecord): CoreState {
  return { ...state, projects: upsertById(state.projects, project, (p) => p.project_id).sort(bySortOrder) };
}

/** プロジェクトを取り除き、所属セッションを「プロジェクトなし」へ移す。 */
function removeProject(state: CoreState, projectId: string): CoreState {
  const sessions = Object.fromEntries(
    Object.entries(state.sessions).map(([id, session]) => {
      if (session.project_id !== projectId) return [id, session];
      const { project_id: _removed, ...rest } = session;
      return [id, rest];
    }),
  );
  return { ...state, projects: state.projects.filter((p) => p.project_id !== projectId), sessions };
}

/** 並べ替え結果の `sort_order` を反映する。結果に無いプロジェクト（並べ替え中に作成されたものなど）は末尾に残す。 */
function applyProjectOrder(state: CoreState, projects: ProjectRecord[]): CoreState {
  const listed = new Set(projects.map((p) => p.project_id));
  return {
    ...state,
    projects: [...[...projects].sort(bySortOrder), ...state.projects.filter((p) => !listed.has(p.project_id))],
  };
}

/** 並べ替え結果の `sort_order` で一覧を置き換え、`workspaceOrder` を並べ直す。一覧に無いワークスペースは末尾に残す。 */
function applyWorkspaceOrder(state: CoreState, workspaces: WorkspaceRecord[]): CoreState {
  const known = workspaces.filter((w) => state.workspaces[w.workspace_id]).sort(bySortOrder);
  const listed = new Set(known.map((w) => w.workspace_id));
  return {
    ...state,
    workspaces: { ...state.workspaces, ...Object.fromEntries(known.map((w) => [w.workspace_id, w])) },
    workspaceOrder: [...known.map((w) => w.workspace_id), ...state.workspaceOrder.filter((id) => !listed.has(id))],
  };
}

function applySessionOrders(state: CoreState, orders: SessionOrderEntry[]): CoreState {
  const sessions = { ...state.sessions };
  for (const { session_id, sort_order, project_sort_order } of orders) {
    const session = sessions[session_id];
    if (session) sessions[session_id] = { ...session, sort_order, project_sort_order };
  }
  return { ...state, sessions };
}

function removeSession(state: CoreState, sessionId: string): CoreState {
  return {
    ...state,
    sessions: omit(state.sessions, sessionId),
    sessionTurns: omit(state.sessionTurns, sessionId),
    sessionLoadErrors: omit(state.sessionLoadErrors, sessionId),
    sessionDrafts: omit(state.sessionDrafts, sessionId),
    queuedPrompts: omit(state.queuedPrompts, sessionId),
    pausedQueueSessions: omit(state.pausedQueueSessions, sessionId),
    queueErrors: omit(state.queueErrors, sessionId),
    pendingSends: omit(state.pendingSends, sessionId),
    unreadReplySessions: omit(state.unreadReplySessions, sessionId),
    searchResults: state.searchResults.filter((hit) => hit.session_id !== sessionId),
    attentionItems: Object.fromEntries(
      Object.entries(state.attentionItems).filter(([, item]) => item.session_id !== sessionId),
    ),
  };
}

function upsertById<T>(list: T[], item: T, id: (value: T) => string): T[] {
  return list.some((x) => id(x) === id(item)) ? list.map((x) => (id(x) === id(item) ? item : x)) : [...list, item];
}

function upsertPushSubscription(state: CoreState, subscription: PushSubscriptionSummary): CoreState {
  return {
    ...state,
    pushSubscriptions: upsertById(state.pushSubscriptions, subscription, (s) => s.subscription_id),
  };
}

/** 失効した端末と、デーモン側で同時に削除されるその端末の Web Push 購読を取り除く。 */
function removeRemoteDevice(state: CoreState, deviceId: string): CoreState {
  return {
    ...state,
    remoteDevices: state.remoteDevices.filter((d) => d.device_id !== deviceId),
    pushSubscriptions: state.pushSubscriptions.filter((s) => s.device_id !== deviceId),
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
  private readonly liveListeners = new Set<LiveEventListener>();
  /** ハイドレーション中に届いた状態変更封筒。完了後に適用する。 */
  private hydrationBuffer: WsServerEnvelope[] | null = null;
  /** 接続ごとの世代番号。切断後に完了した古いハイドレーション結果を破棄する。 */
  private syncGeneration = 0;
  /** `session.events` 取得中のセッションへ届いたイベント。 */
  private readonly pendingAgentEvents = new Map<string, { seqId: number; event: NormalizedAgentEvent; timestampMs: number }[]>();
  private readonly loadTokens = new Map<string, object>();
  private readonly olderLoadTokens = new Map<string, object>();
  /** ワークスペースごとの最新の `canvas.save_layout` 要求。先行保存の遅延応答で後続保存を上書きしない。 */
  private readonly layoutSaveTokens = new Map<string, object>();
  /** ワークスペースごとの最新の `harness.list` 要求。先行要求の遅延応答で一覧を巻き戻さない。 */
  private readonly harnessListTokens = new Map<string, object>();
  /** リプレイ中にワークスペース定義が消え、完了後に一覧を取り直すワークスペース。 */
  private readonly staleHarnessWorkspaces = new Set<string>();
  /** 一覧系 RPC ごとの最新要求。先行要求の遅延応答で一覧を巻き戻さない。 */
  private readonly listTokens = new Map<string, object>();
  /** 最新の PC グループ状態 RPC。先行要求や切断前の遅延応答で新しい状態を上書きしない。 */
  private peerGroupToken: object | null = null;
  private providerConnectionsToken = 0;
  /** リプレイ中に届いた `provider_connections_changed`。完了時に 1 回だけ取り直す。 */
  private staleProviderConnections = false;
  private focusedSessionId: string | null = null;
  private suppressedUnreadSessions = new Set<string>();
  private queueRunnerPromise: Promise<PromptQueueRunner> | null = null;
  private pendingQueueDrains: Set<string> | null = new Set();

  constructor(private readonly rpc: RpcCaller) {}

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  getState = (): CoreState => this.state;

  /** 通知音などのため、ライブ受信した状態変更イベントを購読する。 */
  subscribeLiveEvents(listener: LiveEventListener): () => void {
    this.liveListeners.add(listener);
    return () => this.liveListeners.delete(listener);
  }

  private set(next: CoreState): void {
    if (next === this.state) return;
    this.state = next;
    for (const listener of this.listeners) listener();
  }

  private patch(patch: Partial<CoreState>): void {
    this.set({ ...this.state, ...patch });
  }

  /**
   * ワークスペースと、それに属するセッション・会話・PTY・検索結果・worktree・要対応・Canvas・下書き・
   * DB プロファイル・ワークスペース限定のリモートターゲット（とそのリース・待機列・監査ログ）をまとめて取り除く。
   */
  private removeWorkspace(state: CoreState, workspaceId: string): CoreState {
    const workspaceOrder = state.workspaceOrder.filter((id) => id !== workspaceId);
    const sessionIds = new Set(
      Object.values(state.sessions)
        .filter((session) => session.workspace_id === workspaceId)
        .map((session) => session.session_id),
    );
    for (const sessionId of sessionIds) {
      this.loadTokens.delete(sessionId);
      this.olderLoadTokens.delete(sessionId);
      this.pendingAgentEvents.delete(sessionId);
      this.pendingQueueDrains?.delete(sessionId);
    }
    this.listTokens.delete(`db.profile.list:${workspaceId}`);
    this.listTokens.delete(`remote.target.list:${workspaceId}`);
    this.listTokens.delete(`worktree.list:${workspaceId}`);
    const targetIds = new Set(
      state.remoteTargets.filter((t) => t.workspace_id === workspaceId).map((t) => t.target_id),
    );
    const remote = removeRemoteTargets(state, targetIds);
    return {
      ...remote,
      remoteAuditLogs: state.remoteAuditLogs.filter(
        (entry) => entry.workspace_id !== workspaceId && !targetIds.has(entry.target_id),
      ),
      dbProfilesByWorkspace: omit(state.dbProfilesByWorkspace, workspaceId),
      workspaces: omit(state.workspaces, workspaceId),
      workspaceOrder,
      worktreesByWorkspace: omit(state.worktreesByWorkspace, workspaceId),
      sessions: omitKeys(state.sessions, sessionIds),
      sessionTurns: omitKeys(state.sessionTurns, sessionIds),
      sessionLoadErrors: omitKeys(state.sessionLoadErrors, sessionIds),
      unreadReplySessions: omitKeys(state.unreadReplySessions, sessionIds),
      ptys: Object.fromEntries(Object.entries(state.ptys).filter(([, pty]) => pty.info.workspace_id !== workspaceId)),
      searchResults: state.searchResults.filter((hit) => hit.workspace_id !== workspaceId),
      attentionItems: Object.fromEntries(
        Object.entries(state.attentionItems).filter(([, item]) => item.workspace_id !== workspaceId),
      ),
      canvasGraphs: omit(state.canvasGraphs, workspaceId),
      sessionDrafts: omitKeys(state.sessionDrafts, sessionIds),
      queuedPrompts: omitKeys(state.queuedPrompts, sessionIds),
      pausedQueueSessions: omitKeys(state.pausedQueueSessions, sessionIds),
      queueErrors: omitKeys(state.queueErrors, sessionIds),
      pendingSends: omitKeys(state.pendingSends, sessionIds),
      harnessesByWorkspace: omit(state.harnessesByWorkspace, workspaceId),
      workflowRunsByWorkspace: omit(state.workflowRunsByWorkspace, workspaceId),
      activeWorkspaceId: state.activeWorkspaceId === workspaceId ? (workspaceOrder[0] ?? null) : state.activeWorkspaceId,
    };
  }

  /** `next` で消えたピアセッションの会話・下書き・取得中状態と、消えたピアワークスペースの worktree 一覧を取り除く。 */
  private prunePeerSessions(before: CoreState, next: CoreState): CoreState {
    let state = next;
    const removedWorkspaces = new Set<string>();
    for (const workspaceId of Object.keys(before.peerWorkspaces)) {
      if (next.peerWorkspaces[workspaceId]) continue;
      removedWorkspaces.add(workspaceId);
      this.listTokens.delete(`worktree.list:${workspaceId}`);
    }
    if (removedWorkspaces.size > 0) {
      state = { ...state, worktreesByWorkspace: omitKeys(state.worktreesByWorkspace, removedWorkspaces) };
    }
    const removed = new Set<string>();
    for (const sessionId of Object.keys(before.peerSessions)) {
      if (next.peerSessions[sessionId]) continue;
      removed.add(sessionId);
      this.loadTokens.delete(sessionId);
      this.olderLoadTokens.delete(sessionId);
      this.pendingAgentEvents.delete(sessionId);
      this.suppressedUnreadSessions.delete(sessionId);
      state = removeSession(state, sessionId);
    }
    const orphaned = Object.values(state.peerAttentions).filter((r) => removed.has(r.item.session_id));
    if (orphaned.length === 0) return state;
    return setPeerRecords(state, {
      peerAttentions: omitKeys(state.peerAttentions, new Set(orphaned.map((r) => r.item.attention_id))),
    });
  }

  private applyAgentEvent(
    state: CoreState,
    seqId: number,
    sessionId: string,
    event: NormalizedAgentEvent,
    timestampMs: number,
  ): CoreState {
    const timeline = state.sessionTurns[sessionId];
    if (!timeline) return state;
    if (!timeline.loaded) {
      this.pendingAgentEvents.get(sessionId)?.push({ seqId, event, timestampMs });
      return state;
    }
    if (seqId <= timeline.lastSeqId) return state;
    return {
      ...state,
      sessionTurns: { ...state.sessionTurns, [sessionId]: applyAgentEvent(timeline, seqId, event, timestampMs) },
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
        this.flushStaleProviderConnections();
        return;
      default:
        if (this.hydrationBuffer) this.hydrationBuffer.push(envelope);
        // 未ハイドレーションの封筒は次回のハイドレーションで取り直すため適用しない。
        else if (this.state.hydrated && this.applyStateEnvelope(envelope) && !this.state.isReplaying) {
          for (const listener of this.liveListeners) listener(envelope.event, envelope.seq_id);
        }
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
      if (!replaying) this.flushStaleProviderConnections();
      return;
    }
    // 初回接続、WebView 再生成、またはデーモン再起動で系列が巻き戻った場合は全量を取り直す。
    void this.hydrate(generation, currentSeqId);
  }

  private async hydrate(generation: number, currentSeqId: number): Promise<void> {
    this.hydrationBuffer = [];
    this.loadTokens.clear();
    this.olderLoadTokens.clear();
    this.pendingAgentEvents.clear();
    this.pendingQueueDrains?.clear();
    this.suppressedUnreadSessions.clear();
    this.harnessListTokens.clear();
    this.staleHarnessWorkspaces.clear();
    this.listTokens.clear();
    this.providerConnectionsToken += 1;
    this.staleProviderConnections = false;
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
      providerConnectionsLoading: false,
      workflowRunsByWorkspace: {},
      ...emptyRemoteState(),
    });
    try {
      const [workspaceList, driverList, sessionList, ptyList, attentionList, projectList, peerStatus] = await Promise.all([
        this.rpc("workspace.list"),
        this.rpc("driver.list"),
        this.rpc("session.list", { include_completed: true }),
        this.rpc("pty.list", {}),
        this.rpc("attention.list", {}),
        // プロジェクト未対応のデーモンでもサイドバーを表示できるよう、取得失敗は空一覧として扱う。
        this.rpc("project.list").catch(() => undefined),
        // PC グループ未対応のデーモンや形式外の応答では、ピア状態なしで続行する。
        this.rpc("peer_group.status").then(
          (status) => (Array.isArray(status?.members) ? status : undefined),
          () => undefined,
        ),
      ]);
      if (generation !== this.syncGeneration) return;

      const workspaces = Object.fromEntries(workspaceList.workspaces.map((w) => [w.workspace_id, w]));
      const workspaceOrder = workspaceList.workspaces.map((w) => w.workspace_id);
      const active = this.state.activeWorkspaceId;
      const sessions = Object.fromEntries(sessionList.sessions.map((s) => [s.session_id, s]));
      const peerState = peerStatus
        ? applyPeerGroupStatus({ ...this.state, ...emptyPeerState() }, peerStatus)
        : { ...this.state, ...emptyPeerState() };
      const known = (id: string) => !!sessions[id] || !!peerState.peerSessions[id];
      const hasQueue = (id: string) => known(id) && (this.state.queuedPrompts[id]?.length ?? 0) > 0;
      const filterRec = <T>(rec: Record<string, T>, pred: (id: string) => boolean) =>
        Object.fromEntries(Object.entries(rec).filter(([id]) => pred(id)));
      this.set({
        ...peerState,
        workspaces,
        workspaceOrder,
        activeWorkspaceId: active && workspaces[active] ? active : (workspaceOrder[0] ?? null),
        projects: [...(projectList?.projects ?? [])].sort(bySortOrder),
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
        sessionDrafts: filterRec(this.state.sessionDrafts, known),
        queuedPrompts: filterRec(this.state.queuedPrompts, known),
        pausedQueueSessions: filterRec(this.state.pausedQueueSessions, hasQueue),
        queueErrors: filterRec(this.state.queueErrors, hasQueue),
        unreadReplySessions: filterRec(this.state.unreadReplySessions, known),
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
        if (known(sessionId)) void this.loadSessionEvents(sessionId);
      }
      if (this.state.providerConnectionsLoaded) void this.loadProviderConnections().catch(() => {});
      const activeId = this.state.activeWorkspaceId;
      if (activeId) {
        if (!this.state.workspaces[activeId]?.is_scratch) void this.refreshWorktrees(activeId).catch(() => {});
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
        lastError: formatUserErrorMessage(err),
      });
    }
  }

  /** 重複でなく適用した場合に `true` を返す。 */
  private applyStateEnvelope(envelope: WsServerEnvelope): boolean {
    if (envelope.seq_id <= this.state.highestSeenSeqId) return false;
    const { event } = envelope;
    const before = this.state;
    const next = this.reduce(before, envelope.seq_id, event, envelope.timestamp_ms);
    this.set({
      ...next,
      highestSeenSeqId: envelope.seq_id,
      lastConfirmedSeqId: next.isReplaying ? next.lastConfirmedSeqId : envelope.seq_id,
    });
    if (event.type === "provider_connections_changed") {
      if (next.isReplaying) this.staleProviderConnections = true;
      else void this.loadProviderConnections().catch(() => {});
    }
    // ワークスペース定義が消えると同名の組み込み定義が再び有効になるが、イベントには含まれないため取り直す。
    if (
      event.type === "harness_deleted" &&
      next.harnessesByWorkspace[event.workspace_id]?.length !== before.harnessesByWorkspace[event.workspace_id]?.length
    ) {
      if (next.isReplaying) this.staleHarnessWorkspaces.add(event.workspace_id);
      else void this.loadHarnesses(event.workspace_id).catch(() => {});
    }
    return true;
  }

  /** 現在フォーカス中のセッションを更新し、該当セッションの返答待ち表示を既読にする。 */
  setFocusedSession(sessionId: string | null): void {
    this.focusedSessionId = sessionId;
    if (sessionId && this.state.unreadReplySessions[sessionId] !== undefined) {
      this.markSessionRead(sessionId);
    }
  }

  /** 返答待ちセッションを確認済み（既読）として受信箱から外す。 */
  markSessionRead(sessionId: string): void {
    if (this.state.unreadReplySessions[sessionId] === undefined) return;
    this.patch({ unreadReplySessions: omit(this.state.unreadReplySessions, sessionId) });
  }

  private markUnreadReply(state: CoreState, sessionId: string, timestampMs: number): CoreState {
    if (state.isReplaying || this.focusedSessionId === sessionId || !selectAnySession(state, sessionId)) return state;
    if (state.unreadReplySessions[sessionId] === timestampMs) return state;
    return { ...state, unreadReplySessions: { ...state.unreadReplySessions, [sessionId]: timestampMs } };
  }

  /** セッションの状態遷移（running <-> idle）に応じて返答待ちバッジを更新する。 */
  private syncUnreadOnSessionStatus(
    state: CoreState,
    sessionId: string,
    prevStatus: SessionSummary["status"] | undefined,
    nextStatus: SessionSummary["status"],
    timestampMs: number,
  ): CoreState {
    if (
      !state.isReplaying &&
      nextStatus === "idle" &&
      this.pendingQueueDrains &&
      state.queuedPrompts[sessionId]?.length &&
      !state.pausedQueueSessions[sessionId]
    ) {
      this.pendingQueueDrains.add(sessionId);
    }
    if (nextStatus === "running") {
      this.suppressedUnreadSessions.delete(sessionId);
      return state.unreadReplySessions[sessionId] !== undefined
        ? { ...state, unreadReplySessions: omit(state.unreadReplySessions, sessionId) }
        : state;
    }
    if (prevStatus === "running" && nextStatus === "idle") {
      if (this.suppressedUnreadSessions.delete(sessionId)) return state;
      return this.markUnreadReply(state, sessionId, timestampMs);
    }
    return state;
  }

  private reduce(state: CoreState, seqId: number, event: DaemonEvent, timestampMs: number): CoreState {
    switch (event.type) {
      case "workspace_updated":
        return upsertWorkspace(state, event.workspace);
      case "workspace_deleted":
        return this.removeWorkspace(state, event.workspace_id);
      case "session_updated": {
        const sid = event.session.session_id;
        const prevStatus = state.sessions[sid]?.status;
        const next: CoreState = { ...state, sessions: { ...state.sessions, [sid]: event.session } };
        return this.syncUnreadOnSessionStatus(next, sid, prevStatus, event.session.status, timestampMs);
      }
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
      case "lease_updated":
        return mergeLeases(state, [event.lease]);
      case "lease_queue_updated": {
        const { queue } = event;
        return {
          ...state,
          leaseQueuesByKey: { ...state.leaseQueuesByKey, [leaseQueueKey(queue.target_id, queue.os_user)]: queue },
        };
      }
      case "remote_audit_logged":
        return mergeAuditLogs(state, [event.entry]);
      case "remote_target_updated":
        return upsertRemoteTarget(state, event.target);
      case "remote_target_deleted":
        return removeRemoteTargets(state, new Set([event.target_id]));
      case "db_profile_updated":
        return upsertDbProfile(state, event.profile);
      case "db_profile_deleted":
        return removeDbProfile(state, event.workspace_id, event.profile_id);
      case "remote_device_paired":
        if (event.device.revoked_at_ms !== undefined) return state;
        return { ...state, remoteDevices: upsertById(state.remoteDevices, event.device, (d) => d.device_id) };
      case "remote_device_revoked":
        return removeRemoteDevice(state, event.device_id);
      case "push_subscription_updated":
        return upsertPushSubscription(state, event.subscription);
      case "push_subscription_removed":
        return {
          ...state,
          pushSubscriptions: state.pushSubscriptions.filter((s) => s.subscription_id !== event.subscription_id),
        };
      case "session_imported":
        return upsertSession(state, event.session);
      case "session_deleted":
        this.loadTokens.delete(event.session_id);
        this.olderLoadTokens.delete(event.session_id);
        this.pendingAgentEvents.delete(event.session_id);
        this.pendingQueueDrains?.delete(event.session_id);
        this.suppressedUnreadSessions.delete(event.session_id);
        return removeSession(state, event.session_id);
      case "sessions_reordered":
        return applySessionOrders(state, event.orders);
      case "workspaces_reordered":
        return applyWorkspaceOrder(state, event.workspaces);
      case "project_updated":
        return upsertProject(state, event.project);
      case "project_deleted":
        return removeProject(state, event.project_id);
      case "projects_reordered":
        return { ...state, projects: [...event.projects].sort(bySortOrder) };
      case "pty_deleted":
        return { ...state, ptys: omit(state.ptys, event.pty_id) };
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
      case "agent_event":
      case "peer_agent_event": {
        let next = this.applyAgentEvent(state, seqId, event.session_id, event.event, timestampMs);
        if (
          (event.event.kind === "user_message" || event.event.kind === "turn_started") &&
          next.pendingSends[event.session_id]
        ) {
          next = { ...next, pendingSends: omit(next.pendingSends, event.session_id) };
        }
        if (event.event.kind === "turn_finished") {
          const sid = event.session_id;
          if (event.event.stop_reason === "completed") {
            if (!next.isReplaying && next.queuedPrompts[sid]?.length && !next.pausedQueueSessions[sid]) {
              this.pendingQueueDrains?.add(sid);
            }
            this.suppressedUnreadSessions.delete(sid);
            return this.markUnreadReply(next, sid, timestampMs);
          }
          this.pendingQueueDrains?.delete(sid);
          this.suppressedUnreadSessions.add(sid);
          if (next.queuedPrompts[sid]?.length && !next.pausedQueueSessions[sid]) {
            return { ...next, pausedQueueSessions: { ...next.pausedQueueSessions, [sid]: true } };
          }
        }
        return next;
      }
      case "peer_group_changed": {
        const sameGroup = state.peerGroup?.group?.group_id === event.group?.group_id;
        return this.prunePeerSessions(
          state,
          applyPeerGroupStatus(state, {
            local_peer: event.local_peer,
            group: event.group,
            members: event.members,
            peer_workspaces: sameGroup ? Object.values(state.peerWorkspaces) : [],
            peer_sessions: sameGroup ? Object.values(state.peerSessions) : [],
            peer_attentions: sameGroup ? Object.values(state.peerAttentions) : [],
            ...(sameGroup ? { peer_provider_connections: state.peerProvidersByPeer } : {}),
          }),
        );
      }
      case "peer_snapshot_synced": {
        if (!isActiveRemotePeer(state, event.peer_id)) return state;
        const replacePeer = <T extends { peer_id: string }>(
          prev: Record<string, T>,
          incoming: T[],
          key: (r: T) => string,
        ) =>
          Object.fromEntries([
            ...Object.entries(prev).filter(([, r]) => r.peer_id !== event.peer_id),
            ...incoming.filter((r) => r.peer_id === event.peer_id).map((r) => [key(r), r] as const),
          ]);
        const next = setPeerRecords(
          {
            ...state,
            peerDriversByPeer: { ...state.peerDriversByPeer, [event.peer_id]: event.drivers },
            peerProvidersByPeer:
              event.provider_connections !== undefined
                ? { ...state.peerProvidersByPeer, [event.peer_id]: event.provider_connections }
                : omit(state.peerProvidersByPeer, event.peer_id),
          },
          {
            peerWorkspaces: replacePeer(state.peerWorkspaces, event.workspaces, (r) => r.workspace.workspace_id),
            peerSessions: replacePeer(state.peerSessions, event.sessions, (r) => r.session.session_id),
            peerAttentions: replacePeer(state.peerAttentions, event.attentions, (r) => r.item.attention_id),
          },
        );
        return this.prunePeerSessions(state, next);
      }
      case "peer_session_updated": {
        const sid = event.session.session_id;
        if (parsePeerScopedId(sid)?.peerId !== event.peer_id) return state;
        const prevStatus = state.peerSessions[sid]?.session.status;
        const next = upsertPeerSession(state, event.session, event.peer_name);
        return this.syncUnreadOnSessionStatus(next, sid, prevStatus, event.session.status, timestampMs);
      }
      case "peer_session_deleted":
        return this.prunePeerSessions(
          state,
          setPeerRecords(state, { peerSessions: omit(state.peerSessions, event.session_id) }),
        );
      case "peer_attention_updated":
        if (parsePeerScopedId(event.item.attention_id)?.peerId !== event.peer_id) return state;
        return upsertPeerAttention(state, event.item, event.peer_name);
      default:
        return state;
    }
  }

  // --- セッション履歴 ---------------------------------------------------------

  /** 未取得のセッションだけ `session.events` から会話を再構築する。 */
  ensureSessionEvents(sessionId: string): Promise<void> {
    if (!selectAnySession(this.state, sessionId)) return Promise.resolve();
    if (this.state.sessionTurns[sessionId]) return Promise.resolve();
    return this.loadSessionEvents(sessionId);
  }

  private async fetchEventsRange(
    sessionId: string,
    tailItems: number,
    beforeSeqId: number | undefined,
    isCurrent: () => boolean,
  ): Promise<{ timeline: SessionTimeline; oldestSeqId?: number; olderItemCount?: number } | null> {
    let timeline = emptyTimeline();
    let persistedLastSeqId = 0;
    let oldestSeqId: number | undefined;
    let olderItemCount: number | undefined;
    let firstPage = true;
    for (;;) {
      const page = await this.rpc("session.events", {
        session_id: sessionId,
        ...(firstPage ? { tail_items: tailItems } : { after_seq_id: persistedLastSeqId }),
        ...(beforeSeqId !== undefined ? { before_seq_id: beforeSeqId } : {}),
        limit: EVENTS_PAGE_LIMIT,
      });
      if (!isCurrent()) return null;
      if (firstPage) {
        firstPage = false;
        oldestSeqId = page.oldest_seq_id;
        olderItemCount = page.older_item_count;
      }
      const pageBatch: BatchAgentEvent[] = [];
      for (const persisted of page.events) {
        if (persisted.seq_id > persistedLastSeqId) {
          pageBatch.push({
            seqId: persisted.seq_id,
            event: persisted.event,
            timestampMs: persisted.created_at_ms,
          });
          persistedLastSeqId = persisted.seq_id;
        }
      }
      if (pageBatch.length > 0) {
        timeline = applyAgentEventsBatch(timeline, pageBatch);
      }
      if (!page.has_more || page.events.length === 0) break;
    }
    return { timeline, oldestSeqId, olderItemCount };
  }

  private async loadSessionEvents(sessionId: string): Promise<void> {
    const token = {};
    this.loadTokens.set(sessionId, token);
    this.olderLoadTokens.delete(sessionId);
    this.pendingAgentEvents.set(sessionId, []);
    this.patch({
      sessionTurns: { ...this.state.sessionTurns, [sessionId]: emptyTimeline() },
      sessionLoadErrors: omit(this.state.sessionLoadErrors, sessionId),
    });
    try {
      const fetched = await this.fetchEventsRange(
        sessionId,
        INITIAL_TAIL_ITEMS,
        undefined,
        () => this.loadTokens.get(sessionId) === token,
      );
      if (!fetched) return;
      let timeline: SessionTimeline = {
        ...fetched.timeline,
        ...(fetched.oldestSeqId === undefined ? {} : { oldestSeqId: fetched.oldestSeqId }),
        ...(fetched.olderItemCount === undefined ? {} : { olderItemCount: fetched.olderItemCount }),
      };
      // ピアの永続 seq_id はピア側の採番で、以降の `peer_agent_event` は自端末の封筒 seq_id で並ぶため基準を戻す。
      // 過去取得カーソル `oldestSeqId` はピア側採番のまま維持する。
      if (isPeerScopedId(sessionId)) timeline = { ...timeline, lastSeqId: 0 };
      const pendingBatch: BatchAgentEvent[] = [];
      let pendingLastSeqId = timeline.lastSeqId;
      for (const pending of this.pendingAgentEvents.get(sessionId) ?? []) {
        if (pending.seqId > pendingLastSeqId) {
          pendingBatch.push(pending);
          pendingLastSeqId = pending.seqId;
        }
      }
      if (pendingBatch.length > 0) {
        timeline = applyAgentEventsBatch(timeline, pendingBatch);
      }
      this.patch({ sessionTurns: { ...this.state.sessionTurns, [sessionId]: { ...timeline, loaded: true } } });
    } catch (err) {
      if (this.loadTokens.get(sessionId) !== token) return;
      this.patch({
        sessionTurns: omit(this.state.sessionTurns, sessionId),
        sessionLoadErrors: { ...this.state.sessionLoadErrors, [sessionId]: formatUserErrorMessage(err) },
      });
    } finally {
      if (this.loadTokens.get(sessionId) === token) {
        this.loadTokens.delete(sessionId);
        this.pendingAgentEvents.delete(sessionId);
      }
    }
  }

  /** 未取得の過去チャンクを `before_seq_id` で取得し、最新のタイムライン先頭へ結合する。 */
  async loadOlderSessionEvents(sessionId: string, tailItems = INITIAL_TAIL_ITEMS): Promise<void> {
    if (this.olderLoadTokens.has(sessionId)) return;
    const current = this.state.sessionTurns[sessionId];
    if (!current?.loaded || !current.olderItemCount || current.oldestSeqId === undefined) return;
    const token = {};
    this.olderLoadTokens.set(sessionId, token);
    try {
      const fetched = await this.fetchEventsRange(
        sessionId,
        tailItems,
        current.oldestSeqId,
        () => this.olderLoadTokens.get(sessionId) === token,
      );
      if (!fetched) return;
      const latest = this.state.sessionTurns[sessionId];
      if (!latest) return;
      const merged = prependTimeline(latest, fetched.timeline, {
        oldestSeqId: fetched.oldestSeqId,
        olderItemCount: fetched.olderItemCount ?? 0,
      });
      this.patch({ sessionTurns: { ...this.state.sessionTurns, [sessionId]: merged } });
    } finally {
      if (this.olderLoadTokens.get(sessionId) === token) {
        this.olderLoadTokens.delete(sessionId);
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
    const workspace = this.state.workspaces[workspaceId];
    if (!workspace) return;
    this.patch({ activeWorkspaceId: workspaceId });
    if (!workspace.is_scratch) void this.refreshWorktrees(workspaceId).catch(() => {});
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

  async updateWorkspace(params: WorkspaceUpdateParams): Promise<WorkspaceRecord> {
    const workspace = await this.rpc("workspace.update", params);
    if (this.state.workspaces[workspace.workspace_id]) this.set(upsertWorkspace(this.state, workspace));
    return workspace;
  }

  /** `workspace.list` を再取得し、消失フラグ等を含む最新ワークスペース一覧を反映する。 */
  async refreshWorkspaces(): Promise<WorkspaceRecord[]> {
    const result = await this.latest("workspace.list", () => this.rpc("workspace.list"));
    if (!result) return this.state.workspaceOrder.map((id) => this.state.workspaces[id]).filter(Boolean);
    const list = result.workspaces;
    const incomingIds = new Set(list.map((w) => w.workspace_id));
    let next = this.state;
    for (const existingId of Object.keys(next.workspaces)) {
      if (!incomingIds.has(existingId)) {
        next = this.removeWorkspace(next, existingId);
      }
    }
    const workspaces = Object.fromEntries(list.map((w) => [w.workspace_id, w]));
    const workspaceOrder = list.map((w) => w.workspace_id);
    const active = next.activeWorkspaceId;
    this.set({
      ...next,
      workspaces,
      workspaceOrder,
      activeWorkspaceId: active && workspaces[active] ? active : (workspaceOrder[0] ?? null),
    });
    return list;
  }

  /** 消失したワークスペースのルートパスを新しいディレクトリへ再紐づけし、関連セッション・ワークツリーを更新する。 */
  async rebindWorkspace(params: WorkspaceRebindParams): Promise<WorkspaceRecord> {
    const generation = this.syncGeneration;
    const workspace = await this.rpc("workspace.rebind", params);
    if (generation !== this.syncGeneration) return workspace;
    this.listTokens.delete(`worktree.list:${workspace.workspace_id}`);
    this.set(upsertWorkspace(this.state, workspace));
    if (!workspace.is_git_repo) {
      this.patch({ worktreesByWorkspace: omit(this.state.worktreesByWorkspace, workspace.workspace_id) });
    }
    const { sessions } = await this.rpc("session.list", {
      workspace_id: workspace.workspace_id,
      include_completed: true,
    }).catch(() => ({ sessions: [] as SessionSummary[] }));
    if (generation !== this.syncGeneration) return workspace;
    const currentWorkspace = this.state.workspaces[workspace.workspace_id];
    if (!currentWorkspace || currentWorkspace.updated_at_ms > workspace.updated_at_ms) {
      return workspace;
    }
    if (sessions.length > 0) {
      let next = this.state;
      for (const session of sessions) {
        next = upsertSession(next, session);
      }
      this.set(next);
    }
    if (!currentWorkspace.is_git_repo) {
      this.listTokens.delete(`worktree.list:${currentWorkspace.workspace_id}`);
      this.patch({ worktreesByWorkspace: omit(this.state.worktreesByWorkspace, currentWorkspace.workspace_id) });
    } else if (!currentWorkspace.is_scratch) {
      void this.refreshWorktrees(currentWorkspace.workspace_id).catch(() => {});
    }
    return workspace;
  }

  async reorderWorkspaces(workspaceIds: string[]): Promise<void> {
    const { workspaces } = await this.rpc("workspace.reorder", { workspace_ids: workspaceIds });
    this.set(applyWorkspaceOrder(this.state, workspaces));
  }

  setSidebarGroupMode(mode: SidebarGroupMode): void {
    if (this.state.sidebarGroupMode === mode) return;
    try {
      localStorage.setItem(SIDEBAR_GROUP_MODE_KEY, mode);
    } catch {
      // 保存できなくても、この画面での切替は反映する。
    }
    this.patch({ sidebarGroupMode: mode });
  }

  // --- プロジェクト -------------------------------------------------------------

  async createProject(params: ProjectCreateParams): Promise<ProjectRecord> {
    const project = await this.rpc("project.create", params);
    this.set(upsertProject(this.state, project));
    return project;
  }

  async updateProject(params: ProjectUpdateParams): Promise<ProjectRecord> {
    const project = await this.rpc("project.update", params);
    this.set(upsertProject(this.state, project));
    return project;
  }

  /** 所属セッションは削除せず「プロジェクトなし」へ移す。 */
  async deleteProject(projectId: string): Promise<void> {
    await this.rpc("project.delete", { project_id: projectId });
    this.set(removeProject(this.state, projectId));
  }

  async reorderProjects(projectIds: string[]): Promise<void> {
    const { projects } = await this.rpc("project.reorder", { project_ids: projectIds });
    this.set(applyProjectOrder(this.state, projects));
  }

  /** ピアのワークスペースもピア透過 RPC 経由で一覧を取り直す。 */
  async refreshWorktrees(workspaceId: string): Promise<void> {
    const workspace = selectAnyWorkspace(this.state, workspaceId);
    if (!workspace?.is_git_repo || workspace.is_scratch) return;
    const result = await this.latest(`worktree.list:${workspaceId}`, () =>
      this.rpc("worktree.list", { workspace_id: workspaceId }),
    );
    const latestWorkspace = selectAnyWorkspace(this.state, workspaceId);
    if (!result || !latestWorkspace?.is_git_repo || latestWorkspace.is_scratch) return;
    const { worktrees } = result;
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
    const generation = this.syncGeneration;
    const session = await this.rpc("session.create", params);
    if (generation !== this.syncGeneration) return session;
    const target = parsePeerScopedId(params.workspace_id ?? "");
    if (target) {
      const peerName = this.state.peerWorkspaces[params.workspace_id ?? ""]?.peer_name;
      let next = upsertPeerSession(this.state, session, peerName);
      // スナップショット同期前でも Scratch として表示し、ピア側の一時ディレクトリを見せない。
      if (
        next !== this.state &&
        target.rawId === PEER_SCRATCH_WORKSPACE_SENTINEL &&
        isPeerScopedId(session.workspace_id) &&
        !next.peerWorkspaces[session.workspace_id]
      ) {
        next = setPeerRecords(next, {
          peerWorkspaces: {
            ...next.peerWorkspaces,
            [session.workspace_id]: {
              peer_id: target.peerId,
              peer_name: next.peerSessions[session.session_id].peer_name,
              workspace: {
                workspace_id: session.workspace_id,
                name: "Scratch",
                root_path: "",
                is_git_repo: false,
                is_scratch: true,
                sort_order: 0,
                is_collapsed: false,
                created_at_ms: session.created_at_ms,
                updated_at_ms: session.updated_at_ms,
              },
            },
          },
        });
      }
      this.set(next);
      return session;
    }
    if (!this.state.workspaces[session.workspace_id]) {
      const list = await this.rpc("workspace.list").catch(() => undefined);
      if (generation !== this.syncGeneration) return session;
      if (!this.state.workspaces[session.workspace_id]) {
        const created = list?.workspaces.find((w) => w.workspace_id === session.workspace_id);
        // ワークスペースなしの初回作成で `workspace.list` だけ一時失敗した場合も、
        // 直後の `setActiveWorkspace` や `updateSession` が無言破棄されないよう最小限の暫定レコードを補う。
        const ensured: WorkspaceRecord | undefined =
          created ??
          (!params.workspace_id
            ? {
                workspace_id: session.workspace_id,
                name: "Scratch",
                root_path: session.target.kind === "local" ? session.target.working_dir : "",
                is_git_repo: false,
                is_scratch: true,
                sort_order: this.state.workspaceOrder.length,
                is_collapsed: false,
                created_at_ms: session.created_at_ms,
                updated_at_ms: session.updated_at_ms,
              }
            : undefined);
        if (ensured) {
          const next = upsertWorkspace(this.state, ensured);
          this.set({ ...next, sessions: { ...next.sessions, [session.session_id]: session } });
          return session;
        }
      }
    }
    this.patch({ sessions: { ...this.state.sessions, [session.session_id]: session } });
    return session;
  }

  /** 実ターンのイベントが届くまで `pendingSends` に送信内容を保持する。 */
  async sendTurn(
    sessionId: string,
    prompt: string,
    options: Pick<SessionSendTurnParams, "attachments" | "reasoning_effort"> = {},
  ): Promise<void> {
    const startedAtMs = Date.now();
    const pending: PendingTurnSend = {
      tempTurnId: `pending:${startedAtMs}`,
      prompt,
      attachments: options.attachments ?? [],
      startedAtMs,
    };
    this.patch({ pendingSends: { ...this.state.pendingSends, [sessionId]: pending } });
    try {
      await this.rpc("session.send_turn", { session_id: sessionId, prompt, ...options });
    } finally {
      if (this.state.pendingSends[sessionId] === pending) {
        this.patch({ pendingSends: omit(this.state.pendingSends, sessionId) });
      }
    }
  }

  /** 実行中ターンへ追加のユーザー発話を途中送信する。 */
  steerTurn(
    sessionId: string,
    prompt: string,
    options: Pick<SessionSteerParams, "attachments" | "reasoning_effort"> = {},
  ): Promise<SessionSteerResult> {
    return this.rpc("session.steer", { session_id: sessionId, prompt, ...options });
  }

  async cancelTurn(sessionId: string): Promise<void> {
    await this.rpc("session.cancel_turn", { session_id: sessionId });
  }

  async stopSession(sessionId: string): Promise<void> {
    await this.rpc("session.stop", { session_id: sessionId });
  }

  /** タイトル・プロジェクト・モデル・推論レベル・権限モードを更新する。 */
  async updateSession(params: SessionUpdateParams): Promise<SessionSummary> {
    const session = await this.rpc("session.update", params);
    this.set(upsertSession(this.state, session));
    return session;
  }

  /** 消失したワークツリー紐づけを解除し、作業ディレクトリをワークスペースルートへ戻す。 */
  async clearSessionWorktree(sessionId: string): Promise<SessionSummary> {
    const generation = this.syncGeneration;
    const session = await this.rpc("session.update", {
      session_id: sessionId,
      update_project: false,
      update_model: false,
      update_reasoning_effort: false,
      clear_worktree_path: true,
    });
    if (generation !== this.syncGeneration) return session;
    this.set(upsertSession(this.state, session));
    return session;
  }

  /** 実行中のセッションは `forceStop` で停止してから削除する。 */
  async deleteSession(sessionId: string, forceStop = false): Promise<void> {
    await this.rpc("session.delete", { session_id: sessionId, force_stop: forceStop });
    this.loadTokens.delete(sessionId);
    this.olderLoadTokens.delete(sessionId);
    this.pendingAgentEvents.delete(sessionId);
    const state = this.state.peerSessions[sessionId]
      ? setPeerRecords(this.state, { peerSessions: omit(this.state.peerSessions, sessionId) })
      : this.state;
    this.set(removeSession(state, sessionId));
  }

  async setSessionCompleted(sessionId: string, completed: boolean): Promise<SessionSummary> {
    const { session } = await this.rpc("session.set_completed", { session_id: sessionId, completed });
    this.set(upsertSession(this.state, session));
    return session;
  }

  async reorderSessions(params: SessionReorderParams): Promise<void> {
    const { updated } = await this.rpc("session.reorder", params);
    this.set(applySessionOrders(this.state, updated));
  }

  // --- 推論中待機キュー -------------------------------------------------------------

  /** 初回 `enqueuePrompt` 時に遅延ロードする待機キューランナーを取得する。 */
  getQueueRunner(): Promise<PromptQueueRunner> {
    return (this.queueRunnerPromise ??= import("../composer/promptQueueRunner").then((m) =>
      m.attachPromptQueueRunner(this, this.pendingQueueDrains),
    ).then((r) => {
      this.pendingQueueDrains = null;
      return r;
    }));
  }

  setQueuePaused(sessionId: string, paused: boolean, error?: string | null): void {
    const { pausedQueueSessions, queueErrors, queuedPrompts } = this.state;
    const nextPaused = paused
      ? queuedPrompts[sessionId]?.length
        ? { ...pausedQueueSessions, [sessionId]: true as const }
        : pausedQueueSessions
      : omit(pausedQueueSessions, sessionId);
    if (paused) this.pendingQueueDrains?.delete(sessionId);
    const nextErrors =
      paused && error
        ? { ...queueErrors, [sessionId]: error }
        : !paused || error === null
          ? omit(queueErrors, sessionId)
          : queueErrors;
    this.patch({ pausedQueueSessions: nextPaused, queueErrors: nextErrors });
  }

  enqueuePrompt(sessionId: string, item: QueuedPromptItem, autoDrainIfIdle = true): void {
    const existing = this.state.queuedPrompts[sessionId];
    const clear = !existing?.length;
    this.patch({
      queuedPrompts: { ...this.state.queuedPrompts, [sessionId]: [...(existing ?? []), item] },
      ...(clear ? { pausedQueueSessions: omit(this.state.pausedQueueSessions, sessionId), queueErrors: omit(this.state.queueErrors, sessionId) } : {}),
    });
    const idleReady =
      autoDrainIfIdle &&
      selectAnySession(this.state, sessionId)?.status === "idle" &&
      !this.state.pausedQueueSessions[sessionId];
    if (idleReady) this.pendingQueueDrains?.add(sessionId);
    void this.getQueueRunner()
      .then((r) => {
        if (idleReady) void r.drainSession(sessionId);
      })
      .catch(() => {});
  }

  updateQueuedPrompt(sessionId: string, itemId: string, patch: Partial<Omit<QueuedPromptItem, "id">>): void {
    const queue = this.state.queuedPrompts[sessionId];
    if (!queue?.some((item) => item.id === itemId)) return;
    this.patch({
      queuedPrompts: {
        ...this.state.queuedPrompts,
        [sessionId]: queue.map((item) => (item.id === itemId ? { ...item, ...patch } : item)),
      },
    });
  }

  removeQueuedPrompt(sessionId: string, itemId: string): void {
    const queue = this.state.queuedPrompts[sessionId];
    if (!queue?.some((item) => item.id === itemId)) return;
    this.setQueue(sessionId, queue.filter((item) => item.id !== itemId));
  }

  /** 先頭の待機プロンプトを取り出す。空なら `undefined`。 */
  shiftQueuedPrompt(sessionId: string): QueuedPromptItem | undefined {
    const [head, ...rest] = this.state.queuedPrompts[sessionId] ?? [];
    if (head) this.setQueue(sessionId, rest);
    return head;
  }

  /** 空になったキューは保持しない。 */
  private setQueue(sessionId: string, queue: QueuedPromptItem[]): void {
    const empty = queue.length === 0;
    if (empty) this.pendingQueueDrains?.delete(sessionId);
    this.patch({
      queuedPrompts: empty ? omit(this.state.queuedPrompts, sessionId) : { ...this.state.queuedPrompts, [sessionId]: queue },
      ...(empty ? { pausedQueueSessions: omit(this.state.pausedQueueSessions, sessionId), queueErrors: omit(this.state.queueErrors, sessionId) } : {}),
    });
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

  // --- PC グループ -------------------------------------------------------------

  private applyPeerStatus(status: PeerGroupStatusResult): void {
    this.set(this.prunePeerSessions(this.state, applyPeerGroupStatus(this.state, status)));
  }

  /** 最新の PC グループ要求かつ同じ接続世代の応答だけを状態へ反映し、応答自体は常に返す。 */
  private async peerGroupRequest<T>(request: () => Promise<T>, apply: (result: T) => void): Promise<T> {
    const token = {};
    const generation = this.syncGeneration;
    this.peerGroupToken = token;
    const result = await request();
    if (this.peerGroupToken === token && generation === this.syncGeneration) apply(result);
    return result;
  }

  private peerGroupStatusRequest(request: () => Promise<PeerGroupStatusResult>): Promise<PeerGroupStatusResult> {
    return this.peerGroupRequest(request, (status) => this.applyPeerStatus(status));
  }

  refreshPeerGroup(): Promise<PeerGroupStatusResult> {
    return this.peerGroupStatusRequest(() => this.rpc("peer_group.status"));
  }

  createPeerGroup(params: PeerGroupCreateParams): Promise<PeerGroupStatusResult> {
    return this.peerGroupStatusRequest(() => this.rpc("peer_group.create", params));
  }

  updatePeerGroupSettings(params: PeerGroupUpdateSettingsParams): Promise<PeerGroupStatusResult> {
    return this.peerGroupStatusRequest(() => this.rpc("peer_group.update_settings", params));
  }

  createPeerGroupInvite(params?: PeerGroupCreateInviteParams): Promise<PeerGroupCreateInviteResult> {
    return this.rpc("peer_group.create_invite", params);
  }

  joinPeerGroup(params: PeerGroupJoinParams): Promise<PeerGroupStatusResult> {
    return this.peerGroupStatusRequest(() => this.rpc("peer_group.join", params));
  }

  /** 退出後は自端末だけを残し、ピアの記録と会話を取り除く。 */
  leavePeerGroup(): Promise<PeerGroupLeaveResult> {
    return this.peerGroupRequest(
      () => this.rpc("peer_group.leave"),
      (result) => {
        const current = this.state.peerGroup;
        if (result.left && current) {
          this.applyPeerStatus({ ...current, group: undefined, members: current.members.filter((m) => m.is_self) });
        }
      },
    );
  }

  revokePeerGroupMember(peerId: string): Promise<PeerGroupStatusResult> {
    return this.peerGroupStatusRequest(() => this.rpc("peer_group.revoke_member", { peer_id: peerId }));
  }

  reconnectPeerGroup(): Promise<PeerGroupStatusResult> {
    return this.peerGroupStatusRequest(() => this.rpc("peer_group.reconnect"));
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

  /** 生存中の PTY は `forceKill` で終了させてから削除する。 */
  async deletePty(ptyId: string, forceKill = false): Promise<void> {
    await this.rpc("pty.delete", { pty_id: ptyId, force_kill: forceKill });
    this.patch({ ptys: omit(this.state.ptys, ptyId) });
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
    await this.reloadProviderConnectionsIfUsed();
  }

  async deleteProviderKey(providerId: string): Promise<void> {
    const { status } = await this.rpc("secret.delete_provider_key", { provider_id: providerId });
    this.set(upsertProviderKey(this.state, status));
    await this.reloadProviderConnectionsIfUsed();
  }

  /** キー変更は接続状態と利用可能モデルを変えるため、変更イベントの到着を待たずに取り直す。 */
  private async reloadProviderConnectionsIfUsed(): Promise<void> {
    if (this.state.providerConnectionsLoaded || this.state.providerConnections.length > 0) {
      await this.loadProviderConnections().catch(() => {});
    }
  }

  private flushStaleProviderConnections(): void {
    if (!this.staleProviderConnections) return;
    this.staleProviderConnections = false;
    void this.loadProviderConnections().catch(() => {});
  }

  /** `forceRefresh` は CLI・認証状態を再検査する。後発の要求があれば古い応答は反映しない。 */
  async loadProviderConnections(forceRefresh = false): Promise<void> {
    const token = ++this.providerConnectionsToken;
    const generation = this.syncGeneration;
    this.patch({ providerConnectionsLoading: true });
    try {
      const result = forceRefresh
        ? await this.rpc("provider.connections.refresh", {})
        : await this.rpc("provider.connections.list");
      if (token !== this.providerConnectionsToken) return;
      if (generation !== this.syncGeneration) {
        this.patch({ providerConnectionsLoading: false });
        return;
      }
      this.patch({
        providerConnections: result.providers,
        providerConnectionsCheckedAtMs: result.checked_at_ms,
        providerConnectionsLoaded: true,
        providerConnectionsLoading: false,
      });
    } catch (err) {
      if (token === this.providerConnectionsToken) this.patch({ providerConnectionsLoaded: true, providerConnectionsLoading: false });
      throw err;
    }
  }

  async updateProviderConnection(params: ProviderConnectionUpdateParams): Promise<ProviderConnectionView> {
    const generation = this.syncGeneration;
    const view = await this.rpc("provider.connections.update", params);
    if (generation === this.syncGeneration) this.upsertProviderConnection(view);
    return view;
  }

  async testProviderConnection(providerId: string): Promise<ProviderConnectionTestResult> {
    const generation = this.syncGeneration;
    const result = await this.rpc("provider.connections.test", { provider_id: providerId });
    if (generation === this.syncGeneration) this.upsertProviderConnection(result.provider);
    return result;
  }

  async updateProviderCli(providerId: string): Promise<ProviderCliUpdateResult> {
    const generation = this.syncGeneration;
    const result = await this.rpc("provider.connections.update_cli", { provider_id: providerId });
    if (generation === this.syncGeneration) {
      const wasLoaded = this.state.providerConnectionsLoaded;
      this.upsertProviderConnection(result.provider);
      if (!wasLoaded) void this.loadProviderConnections().catch(() => {});
    }
    return result;
  }

  /** 単一プロバイダーの確定状態を反映し、進行中の古い一覧応答を無効化する。 */
  private upsertProviderConnection(view: ProviderConnectionView): void {
    this.providerConnectionsToken += 1;
    const list = this.state.providerConnections;
    this.patch({
      providerConnectionsLoading: false,
      providerConnections: list.some((p) => p.provider_id === view.provider_id)
        ? list.map((p) => (p.provider_id === view.provider_id ? view : p))
        : [...list, view],
    });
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

  // --- リモート・リース・SFTP・対象 DB --------------------------------------------

  /** `key` ごとに最新要求の応答だけを返す。古い応答・切断前の応答は `undefined`。 */
  private async latest<T>(key: string, request: () => Promise<T>): Promise<T | undefined> {
    const token = {};
    const generation = this.syncGeneration;
    this.listTokens.set(key, token);
    try {
      const result = await request();
      return this.listTokens.get(key) === token && generation === this.syncGeneration ? result : undefined;
    } finally {
      if (this.listTokens.get(key) === token) this.listTokens.delete(key);
    }
  }

  async loadCloudPresets(): Promise<void> {
    const result = await this.latest("remote.preset.list", () => this.rpc("remote.preset.list", {}));
    if (result) this.patch({ cloudPresets: result.presets });
  }

  /** グローバルと `workspaceId` 限定のターゲットを一覧で置き換える。他ワークスペース限定のターゲットは残す。 */
  async loadRemoteTargets(workspaceId: string): Promise<void> {
    const result = await this.latest(`remote.target.list:${workspaceId}`, () =>
      this.rpc("remote.target.list", { workspace_id: workspaceId }),
    );
    if (!result || !this.state.workspaces[workspaceId]) return;
    const listed = new Set(result.targets.map((t) => t.target_id));
    const remoteTargets = this.state.remoteTargets.filter(
      (t) => (t.workspace_id && t.workspace_id !== workspaceId) || listed.has(t.target_id),
    );
    this.set(result.targets.reduce(upsertRemoteTarget, { ...this.state, remoteTargets }));
  }

  /** パスフレーズはストアに保持せず、そのままデーモンへ渡す。 */
  async createRemoteTarget(params: RemoteTargetCreateParams): Promise<RemoteTargetRecord> {
    const target = await this.rpc("remote.target.create", params);
    this.set(upsertRemoteTarget(this.state, target));
    return target;
  }

  async deleteRemoteTarget(targetId: string): Promise<void> {
    await this.rpc("remote.target.delete", { target_id: targetId });
    this.set(removeRemoteTargets(this.state, new Set([targetId])));
  }

  testRemoteTarget(params: RemoteTargetTestParams) {
    return this.rpc("remote.target.test", params);
  }

  /** 稼働中・待機中のリースを一覧で置き換える。取得中にイベントや取得で増えたリースは一覧に無くても残す。 */
  async loadLeases(): Promise<void> {
    const known = new Set(this.state.leases.map((lease) => lease.lease_id));
    const result = await this.latest("lease.list", () => this.rpc("lease.list", { include_ended: false }));
    if (result) this.set(mergeLeases(this.state, result.leases, known));
  }

  async acquireLease(params: LeaseAcquireParams): Promise<LeaseAcquireResult> {
    const result = await this.rpc("lease.acquire", params);
    this.set(mergeLeases(this.state, [result.lease]));
    return result;
  }

  async revokeLease(leaseId: string): Promise<void> {
    const { revoked, promoted_leases } = await this.rpc("lease.revoke", { lease_id: leaseId });
    this.set(mergeLeases(this.state, [revoked, ...promoted_leases]));
  }

  async loadRemoteAudit(params: RemoteAuditListParams): Promise<void> {
    const result = await this.latest("remote.audit.list", () => this.rpc("remote.audit.list", params));
    if (result) this.set(mergeAuditLogs(this.state, result.entries));
  }

  sftpListDir(params: SftpListDirParams) {
    return this.rpc("sftp.list_dir", params);
  }

  sftpReadFile(params: SftpReadFileParams) {
    return this.rpc("sftp.read_file", params);
  }

  sftpWriteFile(params: SftpWriteFileParams) {
    return this.rpc("sftp.write_file", params);
  }

  sftpMkdir(params: SftpMkdirParams) {
    return this.rpc("sftp.mkdir", params);
  }

  sftpRemove(params: SftpRemoveParams) {
    return this.rpc("sftp.remove", params);
  }

  sftpRename(params: SftpRenameParams) {
    return this.rpc("sftp.rename", params);
  }

  async loadDbProfiles(workspaceId: string): Promise<void> {
    const key = `db.profile.list:${workspaceId}`;
    const result = await this.latest(key, () => this.rpc("db.profile.list", { workspace_id: workspaceId }));
    if (!result || !this.state.workspaces[workspaceId]) return;
    this.patch({ dbProfilesByWorkspace: { ...this.state.dbProfilesByWorkspace, [workspaceId]: result.profiles } });
  }

  /** パスワードはストアに保持せず、そのままデーモンへ渡す（OS キーリングへ保存される）。 */
  async createDbProfile(params: DbProfileCreateParams): Promise<DbProfileRecord> {
    const profile = await this.rpc("db.profile.create", params);
    this.set(upsertDbProfile(this.state, profile));
    return profile;
  }

  async deleteDbProfile(workspaceId: string, profileId: string): Promise<void> {
    await this.rpc("db.profile.delete", { workspace_id: workspaceId, profile_id: profileId });
    this.set(removeDbProfile(this.state, workspaceId, profileId));
  }

  inspectDbSchema(params: DbInspectSchemaParams) {
    return this.rpc("db.inspect_schema", params);
  }

  classifySql(params: DbClassifySqlParams) {
    return this.rpc("db.classify_sql", params);
  }

  queryDb(params: DbQueryParams) {
    return this.rpc("db.query", params);
  }

  // --- 遠隔アクセス・Web Push・セッション移植 ------------------------------------------

  remoteAccessStatus() {
    return this.rpc("remote_access.status");
  }

  /** Loopback 専用。遠隔セッションからは `forbidden_origin` で拒否される。 */
  startPairing(rpOrigin: string) {
    return this.rpc("remote_access.pairing.start", { rp_origin: rpOrigin });
  }

  async loadRemoteDevices(): Promise<void> {
    const result = await this.latest("remote_access.device.list", () => this.rpc("remote_access.device.list"));
    if (!result) return;
    this.patch({
      remoteDevices: result.devices.filter((d) => d.revoked_at_ms === undefined),
      currentDeviceId: result.current_device_id,
    });
  }

  async revokeRemoteDevice(deviceId: string): Promise<void> {
    await this.rpc("remote_access.device.revoke", { device_id: deviceId });
    this.set(removeRemoteDevice(this.state, deviceId));
  }

  pushVapidPublicKey() {
    return this.rpc("push.vapid.public_key");
  }

  async loadPushSubscriptions(): Promise<void> {
    const result = await this.latest("push.subscription.list", () => this.rpc("push.subscription.list"));
    if (result) this.patch({ pushSubscriptions: result.subscriptions });
  }

  async subscribePush(params: PushSubscribeParams): Promise<void> {
    this.set(upsertPushSubscription(this.state, await this.rpc("push.subscribe", params)));
  }

  /** `subscription_id` 指定時だけ一覧から取り除く。エンドポイント指定の解除は購読一覧を取り直す。 */
  async unsubscribePush(params: PushUnsubscribeParams): Promise<void> {
    await this.rpc("push.unsubscribe", params);
    if (params.subscription_id) {
      this.patch({ pushSubscriptions: this.state.pushSubscriptions.filter((s) => s.subscription_id !== params.subscription_id) });
    } else {
      await this.loadPushSubscriptions();
    }
  }

  testPush(target: { subscription_id: string } | { webhook_id: string }) {
    return this.rpc("push.test", target);
  }

  listWebhooks() {
    return this.rpc("push.webhook.list");
  }

  /** 生 URL・Bearer トークンはストアに保持せず、そのままデーモンへ渡す。 */
  upsertWebhook(params: PushWebhookUpsertParams) {
    return this.rpc("push.webhook.upsert", params);
  }

  deleteWebhook(webhookId: string) {
    return this.rpc("push.webhook.delete", { webhook_id: webhookId });
  }

  discoverImports(params: ImportDiscoverParams) {
    return this.rpc("import.discover", params);
  }

  previewImport(params: ImportPreviewParams) {
    return this.rpc("import.preview", params);
  }

  /**
   * 自動作成・割当されたワークスペースとセッションを同じ更新で反映し、そのワークスペースをアクティブにする。
   * 後続の `workspace_updated` / `session_imported` イベントとは同じ値の upsert になるため冪等。
   */
  async importSession(params: ImportExecuteParams): Promise<ImportExecuteResult> {
    const result = await this.rpc("import.execute", params);
    // アクティブ WS の切替はセッションを開く呼出し元が行う。0 件からの初回だけ upsertWorkspace が補う。
    const wasZeroWorkspaces = this.state.activeWorkspaceId === null;
    this.set(upsertSession(upsertWorkspace(this.state, result.workspace), result.session));
    if (wasZeroWorkspaces || (result.workspace_created && result.workspace.is_git_repo)) {
      void this.refreshWorktrees(result.workspace.workspace_id).catch(() => {});
    }
    return result;
  }

  async forkSession(params: SessionForkParams): Promise<SessionSummary> {
    const session = await this.rpc("session.fork", params);
    this.set(upsertSession(this.state, session));
    return session;
  }
}
