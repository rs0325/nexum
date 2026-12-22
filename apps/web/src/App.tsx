import type { DaemonEvent, GlossaryScopeTarget } from "@nexum/rpc-types";
import brand from "virtual:nexum-brand";
import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type MouseEvent,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import { ViewBackgroundLayer } from "./appearance/ViewBackgroundLayer";
import {
  activeBackgroundSlot,
  applyCardOpacityVars,
  useAppearanceSettings,
  type BackgroundView,
} from "./appearance/appearanceStore";
import { setComposerInputMode, usePromptSettings } from "./composer/promptSettingsStore";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { Icon, type IconName } from "./components/icons";
import {
  CoreProvider,
  CoreStore,
  isPeerScopedId,
  parsePeerScopedId,
  selectActiveWorkflowRunCount,
  selectPendingAttentionCount,
  useCore,
  useCoreState,
  type ActiveView,
  type SyncStatus,
} from "./core-store";
import { isCookieMode, type ConnectionSnapshot, type ConnectionStatus, type DaemonConnection } from "./daemon-client";
import { subscribeOpenAttention } from "./deep-link";
import { subscribeCloseRequested } from "./desktop-close/desktopCloseBridge";
import { formatUserErrorMessage } from "./errors/formatUserError";
import { getUpdaterSnapshot, shouldShowUpdatePill, updatePillLabel, useAutoUpdateCheck, useUpdater } from "./desktop-updater";
import { glossaryStoreFor, useGlossaryState, useGlossaryStore, type GlossaryModalRequest } from "./glossary/glossaryStore";
import {
  comboFromEvent,
  formatCombo,
  getKeybinds,
  KEYBIND_ACTIONS,
  useKeybindStore,
  type KeybindActionId,
  type KeybindScope,
} from "./keybindings/keybindStore";
import type { RemoteToolTab } from "./modals/RemoteToolsModal";
import type { SessionRecoveryShellActions } from "./panels/AgentSessionPanel";
import {
  activateView,
  closeAllViews,
  closeView,
  minimizeViews,
  openBrowserView,
  openFileView,
  updateBrowserViewMeta,
  useOpenViewsStore,
} from "./open-views/openViewsStore";
import {
  getRightPanePrefs,
  setLeftPaneOpen,
  setRightPaneOpen,
  toggleRightPane,
  useRightPanePrefs,
} from "./right-pane/rightPanePrefs";
import type { NewSessionRequest, RightPaneActions } from "./right-pane/types";
import type { SelectionGlossaryCandidate } from "./components/SelectionContextMenu";
import type { SettingsGlossaryRequest, SettingsTab } from "./settings/SettingsModal";
import type { SoundKind } from "./sound/soundSynth";
import { applyTheme, storedTheme, type Theme } from "./theme";
import { notifyUiReady, notifyWarmReady } from "./ui-ready";
import type { DockOpenMode, DockOpenRequest, DockPanelRef } from "./views/dockTypes";
import type { DockLayoutSessions, WorkspaceDockHandle } from "./views/WorkspaceDockView";

const Sidebar = lazy(() => import("./components/Sidebar"));
const MobileNav = lazy(() => import("./components/MobileNav"));
const WorkspaceDockView = lazy(() => import("./views/WorkspaceDockView"));
const WorkflowCanvasView = lazy(() => import("./views/WorkflowCanvasView"));
const TriageInboxView = lazy(() => import("./views/TriageInboxView"));
const RemoteAuthGate = lazy(() => import("./views/RemoteAuthGate"));
const RemoteSettingsModal = lazy(() => import("./views/RemoteSettingsModal"));
const SessionImportModal = lazy(() => import("./views/SessionImportModal"));
const AboutNoticesModal = lazy(() => import("./components/AboutNoticesModal"));
const UpdateModal = lazy(() => import("./components/UpdateModal"));
const ResourceMonitorModal = lazy(() => import("./components/ResourceMonitorModal"));
const GlossaryModal = lazy(() => import("./glossary/GlossaryModal"));
const RightInspectorPane = lazy(() => import("./right-pane/RightInspectorPane"));
const SettingsModal = lazy(() => import("./settings/SettingsModal"));
const KeybindingsSettingsPanel = lazy(() => import("./keybindings/KeybindingsSettingsPanel"));
const CloseConfirmModal = lazy(() => import("./desktop-close/CloseConfirmModal"));
const SessionCreateModal = lazy(() => import("./components/SessionCreateModal"));
const HarnessSettingsModal = lazy(() => import("./modals/HarnessSettingsModal"));
const UsageModal = lazy(() => import("./modals/UsageModal"));
const GithubModal = lazy(() => import("./modals/GithubModal"));
const RemoteToolsModal = lazy(() => import("./modals/RemoteToolsModal"));
const FileViewerModal = lazy(() => import("./file-viewer/FileViewerModal"));
const IntegratedBrowserModal = lazy(() => import("./browser/IntegratedBrowserModal"));
const SelectionContextMenu = lazy(() => import("./components/SelectionContextMenu"));
const WorkspaceRebindModal = lazy(() => import("./components/WorkspaceRebindModal"));

/**
 * トップバー・サイドバー・モバイルナビ・キーバインドから開く遅延ロードのモーダル。
 * 設定モーダルは開くタブと、辞書タブへ渡す表示要求（`glossary`）または選択語の登録要求（`glossaryRequest`）を持つ。
 */
export type AppModal =
  | { kind: "settings"; tab?: SettingsTab; glossary?: GlossaryModalRequest; glossaryRequest?: SettingsGlossaryRequest }
  | { kind: "harness" | "usage" | "github" | "resources" }
  | { kind: "remoteTools"; tab?: RemoteToolTab };

const MOBILE_QUERY = "(max-width: 767px)";

function isMobileViewport(): boolean {
  return window.matchMedia?.(MOBILE_QUERY).matches === true;
}

const VIEWS: ActiveView[] = ["dock", "canvas", "inbox"];

/** 設定モーダルの辞書タブを要求なしで開いたときの表示要求。再レンダーで辞書画面を作り直さないよう参照を固定する。 */
const DEFAULT_GLOSSARY_TAB: GlossaryModalRequest = { tab: "settings" };

/** OS / WebView 標準の右クリックメニュー（コピー・貼り付け等）を残す入力要素。 */
const NATIVE_CONTEXT_MENU = 'input, textarea, [contenteditable="true"]';

/** ボタンのツールチップへ現在のキー割り当てを併記する。未割当ならラベルだけを返す。 */
function shortcutTitle(label: string, combo: string | null): string {
  return combo ? `${label} (${formatCombo(combo)})` : label;
}

function isEditableTarget(target: EventTarget | null): boolean {
  return (
    target instanceof HTMLElement &&
    (target.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName))
  );
}

/** 遅延読み込み中の要素にも届くよう、見つかるまで数フレーム待ってフォーカスする。 */
function focusWhenReady(selector: string, frames = 30) {
  const element = document.querySelector<HTMLElement>(selector);
  if (element) {
    element.focus();
    return;
  }
  if (frames > 0) requestAnimationFrame(() => focusWhenReady(selector, frames - 1));
}

/** キーバインドのスコープが、イベントの発生位置で有効か。`attention` / `fileViewer` は各画面が自前で判定する。 */
function scopeAllows(scope: KeybindScope, target: EventTarget | null): boolean {
  switch (scope) {
    case "global":
      return true;
    case "nonInput":
      return !isEditableTarget(target);
    // 表示中の Dock が 2 ペイン以上のときだけ有効にし、単一ペインでは既定動作を妨げない。
    case "split":
      return !isEditableTarget(target) && document.querySelector(".nx-split-root[data-multi='true']") !== null;
    case "composer":
      return target instanceof Element && target.closest("[data-composer-session-id]") !== null;
    default:
      return false;
  }
}

function formatUptime(ms: number): string {
  const total = Math.floor(ms / 1000);
  const days = Math.floor(total / 86_400);
  const clock = [Math.floor(total / 3600) % 24, Math.floor(total / 60) % 60, total % 60]
    .map((n) => String(n).padStart(2, "0"))
    .join(":");
  return days > 0 ? `${days}d ${clock}` : clock;
}

/** `enabled` の間だけ 1 秒ごとに現在時刻を更新する。 */
function useNow(enabled: boolean): number {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!enabled) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [enabled]);
  return now;
}

/** ライブ受信イベントに対応する通知音。鳴らさないイベントは `null`。 */
function soundKindFor(event: DaemonEvent): SoundKind | null {
  if (event.type === "attention_created") return event.item.status === "pending" ? "attention" : null;
  if (event.type !== "agent_event") return null;
  if (event.event.kind === "session_error") return "error";
  if (event.event.kind !== "turn_finished") return null;
  return event.event.stop_reason === "completed" ? "complete" : event.event.stop_reason === "error" ? "error" : null;
}

/** カスタム統合タイトルバーが有効なデスクトップシェルのウィンドウ操作ブリッジ。 */
function customTitlebarBridge(): NexumWindowBridge | undefined {
  const bridge = window.__NEXUM_WINDOW__;
  return bridge?.customTitlebar === true ? bridge : undefined;
}

/** 起動スプラッシュを諦めて接続状態ページへ切り替えるまでの待機時間。 */
const STARTUP_SPLASH_TIMEOUT_MS = 12_000;

/** ドラッグを開始しないトップバー内の操作要素。 */
const TITLEBAR_INTERACTIVE = "button, a, input, select, textarea, label, [role='button'], [role='group']";

/** 非 macOS のカスタムタイトルバーに置く最小化・最大化/復元・閉じるボタン。 */
function WindowControls({ bridge }: { bridge: NexumWindowBridge }) {
  const { t } = useTranslation();
  const [maximized, setMaximized] = useState(false);
  useEffect(() => {
    let active = true;
    bridge
      .isMaximized()
      .then((value) => active && setMaximized(value))
      .catch(() => {});
    const unsubscribe = bridge.onMaximizeChanged(setMaximized);
    return () => {
      active = false;
      unsubscribe();
    };
  }, [bridge]);
  const maximizeLabel = t(maximized ? "windowControls.restore" : "windowControls.maximize");
  return (
    <div className="window-controls">
      <button
        type="button"
        aria-label={t("windowControls.minimize")}
        title={t("windowControls.minimize")}
        onClick={() => void bridge.minimize().catch(() => {})}
      >
        <Icon name="winMinimize" />
      </button>
      <button
        type="button"
        aria-label={maximizeLabel}
        title={maximizeLabel}
        onClick={() => void bridge.toggleMaximize().catch(() => {})}
      >
        <Icon name={maximized ? "winRestore" : "winMaximize"} />
      </button>
      <button
        type="button"
        className="window-close"
        aria-label={t("windowControls.close")}
        title={t("windowControls.close")}
        onClick={() => void bridge.requestClose().catch(() => {})}
      >
        <Icon name="winClose" />
      </button>
    </div>
  );
}

/** 背景画像を最背面に敷けるビュー領域。画像の有無を `data-has-custom-bg` で CSS へ伝える。 */
function BackgroundViewLayer({ view, hidden, children }: { view: BackgroundView; hidden?: boolean; children: ReactNode }) {
  const hasBackground = activeBackgroundSlot(useAppearanceSettings(), view) !== null;
  return (
    <div className="workbench-layer" data-view={view} data-has-custom-bg={hasBackground ? "true" : undefined} hidden={hidden}>
      <ViewBackgroundLayer view={view} />
      {children}
    </div>
  );
}

function LogoMark({ className = "logo" }: { className?: string }) {
  return (
    <svg className={className} viewBox="0 0 24 24" aria-hidden="true">
      <circle cx="6" cy="6" r="2.5" />
      <circle cx="18" cy="6" r="2.5" />
      <circle cx="12" cy="18" r="2.5" />
      <path d="M8 7.5 10.8 16M16 7.5 13.2 16M8.5 6h7" />
    </svg>
  );
}

/** 初期ハイドレーション完了まで中央にロゴだけを点滅表示する起動画面。 */
function StartupSplash({ onTitlebarMouseDown }: { onTitlebarMouseDown: (event: MouseEvent<HTMLElement>) => void }) {
  const { t } = useTranslation();
  return (
    <main
      className="nx-startup-splash"
      data-startup-splash="true"
      role="status"
      aria-label={t("status.connecting")}
      onMouseDown={onTitlebarMouseDown}
    >
      <LogoMark className="logo nx-startup-logo" />
    </main>
  );
}

/** デーモン接続状態のピル。狭い幅ではドットだけに縮め、状態はツールチップで示す。 */
function StatusPill({ status, sync }: { status: ConnectionStatus; sync: SyncStatus }) {
  const { t } = useTranslation();
  const shown = status === "connected" && (sync === "hydrating" || sync === "replaying") ? "syncing" : status;
  const label = t(`status.${shown}`);
  return (
    <span className="status-pill" data-status={shown} role="status" title={`${brand.daemonName}: ${label}`}>
      <span className="status-dot" aria-hidden="true" />
      <span className="status-daemon">{brand.daemonName}</span>
      <span className="status-label">{label}</span>
    </span>
  );
}

/** 更新あり・適用中だけ表示するトップバーのピル。クリックでアップデートモーダルを開く。 */
function UpdatePill({ onOpen }: { onOpen: () => void }) {
  const { t } = useTranslation();
  const updater = useUpdater();
  if (updater === null || !shouldShowUpdatePill(updater)) return null;
  const label = updatePillLabel(t, updater);
  return (
    <button type="button" className="update-pill" data-status={updater.status} aria-label={label} onClick={onOpen}>
      <Icon name="update" />
      <span className="update-pill-label">{label}</span>
    </button>
  );
}

function Field({ label, children, mono }: { label: string; children: ReactNode; mono?: boolean }) {
  return (
    <div className="field">
      <dt>{label}</dt>
      <dd className={mono ? "mono" : undefined}>{children}</dd>
    </div>
  );
}

function Notice({ snapshot }: { snapshot: ConnectionSnapshot }) {
  const { t } = useTranslation();
  const daemon = brand.daemonName;
  const host = `127.0.0.1:${brand.defaultDaemonPort}`;
  switch (snapshot.status) {
    case "unconfigured":
      return (
        <section className="notice" data-tone="neutral">
          <h2>{t("notice.unconfiguredTitle", { daemon })}</h2>
          <p>{t("notice.unconfiguredBody")}</p>
          <pre className="code">
            {`VITE_NEXUM_DAEMON_HTTP_URL=http://${host}\nVITE_NEXUM_DAEMON_WS_URL=ws://${host}/ws\nVITE_NEXUM_AUTH_TOKEN=<daemon.token>`}
          </pre>
          <p className="muted">{t("notice.unconfiguredToken", { daemon })}</p>
        </section>
      );
    case "unauthorized":
      return (
        <section className="notice" data-tone="error">
          <h2>{t("notice.unauthorizedTitle")}</h2>
          <p>{t("notice.unauthorizedBody", { daemon })}</p>
        </section>
      );
    case "reconnecting":
      return (
        <section className="notice" data-tone="attention">
          <h2>{t("notice.reconnectingTitle", { daemon })}</h2>
          <p>{t("notice.reconnectingBody", { daemon })}</p>
        </section>
      );
    case "error":
      return (
        <section className="notice" data-tone="error">
          <h2>{t("notice.errorTitle", { daemon })}</h2>
          <p className="mono">{formatUserErrorMessage(snapshot.lastError)}</p>
        </section>
      );
    default:
      return null;
  }
}

/** ハイドレーション失敗の通知。再試行は再接続で `connected` から取り直す。 */
function HydrationErrorNotice({ connection }: { connection: DaemonConnection }) {
  const { t } = useTranslation();
  const sync = useCoreState((s) => s.connectionStatus);
  const error = useCoreState((s) => s.lastError);
  if (sync !== "error" || !error) return null;
  return (
    <section className="notice" data-tone="error" role="alert">
      <h2>{t("notice.hydrationFailedTitle", { daemon: brand.daemonName })}</h2>
      <p className="mono">{formatUserErrorMessage(error)}</p>
      <div>
        <button type="button" className="button" onClick={() => connection.reconnect()}>
          {t("notice.hydrationRetry")}
        </button>
      </div>
    </section>
  );
}

/** 初期ハイドレーション前に表示するデーモン接続状態ページ。 */
function StatusPage({ connection }: { connection: DaemonConnection }) {
  const { t, i18n } = useTranslation();
  const snapshot = useSyncExternalStore(connection.subscribeDetail, connection.getSnapshot);
  const now = useNow(snapshot.nextRetryAt !== null);
  const unknown = t("daemon.unknown");
  const { info, config } = snapshot;
  return (
    <div className="page">
      <main className="content">
        <Notice snapshot={snapshot} />
        <HydrationErrorNotice connection={connection} />
        <div className="cards">
          <section className="card">
            <header className="card-header">
              <h2>{t("daemon.title")}</h2>
            </header>
            <dl className="fields">
              <Field label={t("daemon.name")} mono>
                {info?.daemon_name ?? brand.daemonName}
              </Field>
              <Field label={t("daemon.version")} mono>
                {info ? `v${info.version}` : unknown}
              </Field>
              <Field label={t("daemon.pid")} mono>
                {info?.pid ?? unknown}
              </Field>
              <Field label={t("daemon.uptime")} mono>
                {snapshot.uptimeMs === null ? unknown : formatUptime(snapshot.uptimeMs)}
              </Field>
              <Field label={t("daemon.lastSeqId")} mono>
                {snapshot.lastSeqId > 0 ? snapshot.lastSeqId : unknown}
              </Field>
              <Field label={t("daemon.lastHeartbeat")} mono>
                {snapshot.lastHeartbeatAt === null
                  ? unknown
                  : new Date(snapshot.lastHeartbeatAt).toLocaleTimeString(i18n.resolvedLanguage)}
              </Field>
            </dl>
          </section>

          <section className="card">
            <header className="card-header">
              <h2>{t("connection.title")}</h2>
              <button
                type="button"
                className="button"
                disabled={snapshot.status === "unconfigured"}
                onClick={() => connection.reconnect()}
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <path d="M20 11a8 8 0 1 0-2.3 5.7M20 4v7h-7" />
                </svg>
                {t("connection.reconnect")}
              </button>
            </header>
            <dl className="fields">
              <Field label={t("connection.httpUrl")} mono>
                {config?.daemon_http_url ?? unknown}
              </Field>
              <Field label={t("connection.wsUrl")} mono>
                {config?.daemon_ws_url ?? unknown}
              </Field>
              <Field label={t("connection.attempt")} mono>
                {snapshot.retryAttempt}
              </Field>
              <Field label={t("connection.nextRetry")} mono>
                {snapshot.nextRetryAt === null
                  ? unknown
                  : t("connection.nextRetryIn", {
                      seconds: Math.max(0, Math.ceil((snapshot.nextRetryAt - now) / 1000)),
                    })}
              </Field>
              <Field label={t("connection.lastError")} mono>
                {snapshot.lastError ? formatUserErrorMessage(snapshot.lastError) : unknown}
              </Field>
            </dl>
          </section>
        </div>
      </main>
    </div>
  );
}

/** Dock / Canvas / Inbox の即時切替スイッチ。キーボード切替は `keybindStore` のディスパッチャが担う。 */
function ViewSwitcher() {
  const { t } = useTranslation();
  const { store } = useCore();
  const activeView = useCoreState((s) => s.activeView);
  const pendingCount = useCoreState(selectPendingAttentionCount);
  return (
    <div className="segmented view-switcher" role="group" aria-label={t("views.label")}>
      {VIEWS.map((view, index) => (
        <button
          key={view}
          type="button"
          aria-pressed={activeView === view}
          title={t("views.shortcut", { view: t(`views.${view}`), key: index + 1 })}
          onClick={() => store.setActiveView(view)}
        >
          {t(`views.${view}`)}
          {view === "inbox" && pendingCount > 0 && (
            <span className="count-badge" aria-label={t("views.pendingCount", { count: pendingCount })}>
              {pendingCount}
            </span>
          )}
        </button>
      ))}
    </div>
  );
}

/** ハーネス設定モーダルの起動ボタン。実行中・ゲート待ちのワークフロー数を併記し、狭い幅ではアイコンだけにする。 */
function HarnessButton({ onOpen }: { onOpen: () => void }) {
  const { t } = useTranslation();
  const runCount = useCoreState(selectActiveWorkflowRunCount);
  return (
    <button
      type="button"
      className="button topbar-tool topbar-harness"
      aria-label={t("harnessModal.open")}
      title={t("harnessModal.open")}
      onClick={onOpen}
    >
      <Icon name="sliders" />
      <span className="topbar-harness-label">{t("harnessModal.open")}</span>
      {runCount > 0 && (
        <span className="count-badge" aria-label={t("harness.activeRuns", { count: runCount })}>
          {runCount}
        </span>
      )}
    </button>
  );
}

/** トップバー右ゾーンのアイコンボタン。 */
function TopbarIconButton({
  icon,
  label,
  className,
  onClick,
}: {
  icon: IconName;
  label: string;
  className?: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      className={className ? `icon-button ${className}` : "icon-button"}
      aria-label={label}
      title={label}
      onClick={onClick}
    >
      <Icon name={icon} />
    </button>
  );
}

interface InspectorPaneProps {
  workspaceId: string | null;
  activeSessionId: string | null;
  onOpen: (workspaceId: string, ref: DockPanelRef) => void;
  onNewSession: (request: NewSessionRequest) => void;
}

/**
 * 右ペインへ選択中ワークスペースに絞り込んだ一覧と操作を渡す。開いている間だけ描画し、遅延チャンクもその時に読み込む。
 * 接続先 PC のワークスペースはピア透過 RPC で扱えるワークツリーだけを取り直し、ワークフロー実行は取得しない。
 */
function InspectorPane({ workspaceId, activeSessionId, onOpen, onNewSession }: InspectorPaneProps) {
  const { store, connection } = useCore();
  const workspaces = useCoreState((s) => s.workspaces);
  const peerWorkspaces = useCoreState((s) => s.peerWorkspaces);
  const peerSessions = useCoreState((s) => s.peerSessions);
  const worktreesByWorkspace = useCoreState((s) => s.worktreesByWorkspace);
  const ptys = useCoreState((s) => s.ptys);
  const sessionMap = useCoreState((s) => s.sessions);
  const runsByWorkspace = useCoreState((s) => s.workflowRunsByWorkspace);
  const activeTimeline = useCoreState((s) => (activeSessionId ? s.sessionTurns[activeSessionId] : undefined));
  useEffect(() => {
    if (activeSessionId) void store.ensureSessionEvents(activeSessionId);
  }, [store, activeSessionId]);
  const terminals = useMemo(
    () => Object.values(ptys).filter((pty) => pty.info.workspace_id === workspaceId),
    [ptys, workspaceId],
  );
  const peerRecord = workspaceId && !workspaces[workspaceId] ? peerWorkspaces[workspaceId] : undefined;
  const peerName = peerRecord?.peer_name ?? null;
  const sessions = useMemo(
    () =>
      peerRecord
        ? Object.values(peerSessions)
            .map((record) => record.session)
            .filter((session) => session.workspace_id === workspaceId)
        : Object.values(sessionMap).filter((session) => session.workspace_id === workspaceId),
    [peerRecord, peerSessions, sessionMap, workspaceId],
  );
  const activeWorkspace = workspaceId ? (workspaces[workspaceId] ?? peerRecord?.workspace ?? null) : null;
  const isScratchWorkspace = activeWorkspace?.is_scratch === true;
  // 失効直後でピアの記録が消えていても、スコープ付き ID なら自端末の一覧を取りに行かない。
  const isPeer = peerName !== null || isPeerScopedId(workspaceId);
  useEffect(() => {
    if (!workspaceId) return;
    if (!isScratchWorkspace) void store.refreshWorktrees(workspaceId).catch(() => {});
    if (!isPeer) void store.refreshWorkflowRuns(workspaceId).catch(() => {});
  }, [store, workspaceId, isScratchWorkspace, isPeer]);
  const actions = useMemo<RightPaneActions>(
    () => ({
      openPanel: onOpen,
      requestNewSession: onNewSession,
      createWorktree: (params) => store.createWorktree(params),
      removeWorktree: (id, path) => store.removeWorktree(id, path),
      createTerminal: (params) => store.createPty(params),
      killTerminal: (ptyId) => store.killPty(ptyId),
      deleteTerminal: (ptyId, forceKill) => store.deletePty(ptyId, forceKill),
      stopSession: (sessionId) => store.stopSession(sessionId),
      cancelWorkflow: (runId) => store.cancelWorkflow(runId),
    }),
    [store, onOpen, onNewSession],
  );
  return (
    <Suspense fallback={null}>
      <RightInspectorPane
        workspace={activeWorkspace}
        activeSessionId={activeSessionId}
        activeTimeline={activeTimeline}
        worktrees={workspaceId ? (worktreesByWorkspace[workspaceId] ?? []) : []}
        terminals={terminals}
        sessions={sessions}
        workflowRuns={workspaceId ? (runsByWorkspace[workspaceId] ?? []) : []}
        rpc={connection.callRpc}
        actions={actions}
        onClose={() => setRightPaneOpen(false)}
        peerName={peerName}
      />
    </Suspense>
  );
}

/** 設定モーダルの埋め込みタブ。背景・見出し・枠は設定モーダルのスコープ CSS で打ち消す。 */
function EmbeddedTab({ children }: { children: ReactNode }) {
  return (
    <div className="nx-settings-embedded-host">
      <Suspense fallback={null}>{children}</Suspense>
    </div>
  );
}

const noop = () => {};

interface WorkbenchProps {
  snapshot: ConnectionSnapshot;
  sidebarOpen: boolean;
  onSidebarOpenChange: (open: boolean) => void;
  modal: AppModal | null;
  onModal: (modal: AppModal | null) => void;
  onOpenUpdater: () => void;
  theme: Theme;
  onThemeChange: (theme: Theme) => void;
  /** 選択語の辞書登録要求で、設定モーダルの辞書タブを開く。 */
  onRegisterGlossaryTerm: (request: SettingsGlossaryRequest) => void;
  /** 起動 URL の `?view=triage&attention=<id>` で指定された要対応。開いた後に `onInitialAttentionConsumed` を呼ぶ。 */
  initialAttentionId: string | null;
  onInitialAttentionConsumed: () => void;
  /** アプリ最上位のオーバーレイ（終了確認・更新モーダル等）が表示中なら OpenViews を一時退避する。 */
  overlayOpen?: boolean;
}

/**
 * サイドバーと 3 ビュー（セッション Dock / Canvas / Inbox）からなるワークベンチ。
 *
 * Dock はビュー切替中もアンマウントせず `hidden` で隠し、PTY バッファ・WebSocket・分割状態を保持する。
 * Canvas・Inbox は選択中だけ描画し、初回選択時に遅延チャンクを読み込む。
 * モバイル幅ではサイドバーをドロワーとして重ね、下部ナビゲーションを表示する。
 * `keybindStore` の割当てをウィンドウ単位で一元的に解釈し、各操作へ振り分ける。
 */
function Workbench({
  snapshot,
  sidebarOpen,
  onSidebarOpenChange,
  modal,
  onModal,
  onOpenUpdater,
  theme,
  onThemeChange,
  onRegisterGlossaryTerm,
  initialAttentionId,
  onInitialAttentionConsumed,
  overlayOpen = false,
}: WorkbenchProps) {
  const { t } = useTranslation();
  const { store, connection } = useCore();
  const activeId = useCoreState((s) => s.activeWorkspaceId);
  const activeView = useCoreState((s) => s.activeView);
  const workspaces = useCoreState((s) => s.workspaces);
  const workspaceOrder = useCoreState((s) => s.workspaceOrder);
  const peerGroup = useCoreState((s) => s.peerGroup);
  const peerSessions = useCoreState((s) => s.peerSessions);
  const peerWorkspaces = useCoreState((s) => s.peerWorkspaces);
  const { rightOpen } = useRightPanePrefs();
  const { composerInputMode } = usePromptSettings();
  const glossary = useGlossaryStore();
  const glossaryModal = useGlossaryState((s) => s.modal);
  const dockRef = useRef<WorkspaceDockHandle>(null);
  const [openRequest, setOpenRequest] = useState<DockOpenRequest | null>(null);
  const [inboxFocus, setInboxFocus] = useState<string | null>(null);
  const [activeSessionId, setActiveSessionId] = useState<string | null>(null);
  const [openSessionIds, setOpenSessionIds] = useState<string[]>([]);
  const [newSession, setNewSession] = useState<NewSessionRequest | null>(null);
  const [rebindWorkspaceId, setRebindWorkspaceId] = useState<string | null>(null);
  const rebindWorkspace = rebindWorkspaceId ? workspaces[rebindWorkspaceId] : undefined;
  // 自端末のワークスペースが無い状態で接続先 PC のセッションを開いたとき、Dock を載せるピアのワークスペース。
  const [peerDockWorkspaceId, setPeerDockWorkspaceId] = useState<string | null>(null);
  const dockWorkspaceId = activeId ?? (peerGroup?.group ? peerDockWorkspaceId : null);
  const { views, activeViewId, minimized } = useOpenViewsStore();
  // 終了確認・更新・設定等の別モーダル表示中はネイティブ子 WebView 含む OpenViews を一時非マウントし Z オーダー衝突を防ぐ。
  const openViewSuppressed = overlayOpen || modal !== null || newSession !== null || rebindWorkspace !== undefined;
  const openView = minimized || openViewSuppressed ? null : (views.find((view) => view.id === activeViewId) ?? null);
  const open = useCallback(
    (workspaceId: string, ref: DockPanelRef, mode?: DockOpenMode) => {
      const state = store.getState();
      if (isPeerScopedId(workspaceId)) {
        // 接続先 PC のパネルは表示中の Dock に開く。自端末のワークスペースが無ければピアのワークスペースで Dock を載せる。
        if (!state.activeWorkspaceId) setPeerDockWorkspaceId((prev) => prev ?? workspaceId);
      } else {
        if (!state.workspaces[workspaceId]) return;
        // 引継ぎで別ワークスペースのセッションを開く場合も、その Dock をマウントしてからタブを開く。
        if (state.activeWorkspaceId !== workspaceId) store.setActiveWorkspace(workspaceId);
      }
      store.setActiveView("dock");
      setOpenRequest((prev) => ({ workspaceId, ref, nonce: (prev?.nonce ?? 0) + 1, ...(mode ? { mode } : {}) }));
      if (ref.kind === "session") setActiveSessionId((prev) => (prev === ref.sessionId ? prev : ref.sessionId));
      if (isMobileViewport()) onSidebarOpenChange(false);
    },
    [store, onSidebarOpenChange],
  );
  const openSession = useCallback(
    (workspaceId: string, sessionId: string) => open(workspaceId, { kind: "session", sessionId }),
    [open],
  );
  // 選択中ワークスペースに属さない（切替・削除された）セッションは選択中として扱わない。
  // 接続先 PC のセッションは別 PC のワークスペースに属したまま表示中の Dock に開くため、ワークスペースを問わない。
  const sessions = useCoreState((s) => s.sessions);
  const activeSession = !activeSessionId
    ? null
    : sessions[activeSessionId]?.workspace_id === activeId
      ? sessions[activeSessionId]
      : (peerSessions[activeSessionId]?.session ?? null);
  useEffect(() => {
    if (activeSessionId && !activeSession) setActiveSessionId(null);
  }, [activeSessionId, activeSession]);
  useEffect(() => {
    if (!dockWorkspaceId) setOpenSessionIds((prev) => (prev.length === 0 ? prev : []));
  }, [dockWorkspaceId]);
  // 自端末のワークスペースができたら、またはピアのワークスペースが失効して開いたセッションも無くなったら、
  // ピアの Dock を外して空のペインを残さない。
  useEffect(() => {
    if (peerDockWorkspaceId === null) return;
    if (activeId !== null || (!peerWorkspaces[peerDockWorkspaceId] && openSessionIds.length === 0)) {
      setPeerDockWorkspaceId(null);
    }
  }, [peerDockWorkspaceId, activeId, peerWorkspaces, openSessionIds]);
  const activeSessionKey = activeSession?.session_id ?? null;
  // 辞書のプロジェクト・セッション文脈は自端末の記録だけを指す。
  const localSession = activeSession && !isPeerScopedId(activeSession.session_id) ? activeSession : null;
  const activeProjectId = localSession?.project_id ?? null;
  const glossarySessionId = localSession?.session_id ?? null;
  useEffect(() => {
    void glossary.setContext({ workspaceId: activeId, projectId: activeProjectId, sessionId: glossarySessionId });
  }, [glossary, activeId, activeProjectId, glossarySessionId]);
  const openGlossary = useCallback(
    (target: GlossaryScopeTarget) => {
      void glossary.setContext({
        workspaceId: target.workspace_id ?? store.getState().activeWorkspaceId,
        projectId: target.project_id ?? null,
        sessionId: target.session_id ?? null,
      });
      glossary.openModal("custom");
    },
    [glossary, store],
  );
  // 辞書ストアへの表示要求（用語ポップオーバー・サイドバー）は設定モーダルの辞書タブで受ける。
  useEffect(() => {
    if (!glossaryModal) return;
    onModal({ kind: "settings", tab: "glossary", glossary: glossaryModal });
    glossary.closeModal();
  }, [glossaryModal, glossary, onModal]);
  const openInbox = useCallback(
    (attentionId: string) => {
      setInboxFocus(attentionId);
      store.setActiveView("inbox");
    },
    [store],
  );
  useEffect(() => {
    if (activeView !== "inbox") setInboxFocus(null);
    store.setFocusedSession(activeView === "dock" ? activeSessionKey : null);
  }, [store, activeView, activeSessionKey]);
  useEffect(() => {
    if (!initialAttentionId) return;
    openInbox(initialAttentionId);
    onInitialAttentionConsumed();
  }, [initialAttentionId, openInbox, onInitialAttentionConsumed]);
  useEffect(() => subscribeOpenAttention(openInbox), [openInbox]);
  const requestNewSession = useCallback((workspaceId: string | null) => setNewSession({ workspaceId }), []);
  // 接続先 PC のワークスペースを指す要求は、その PC 上での作成として開く。
  const requestSessionCreate = useCallback((request: NewSessionRequest) => {
    const peerId = request.targetPeerId ?? (request.workspaceId ? parsePeerScopedId(request.workspaceId)?.peerId : undefined);
    setNewSession(peerId ? { ...request, targetPeerId: peerId } : request);
  }, []);
  const openProviderSettings = useCallback(() => onModal({ kind: "settings", tab: "providers" }), [onModal]);
  const openPeerGroupSettings = useCallback(() => onModal({ kind: "settings", tab: "peerGroup" }), [onModal]);
  const syncLayoutSessions = useCallback(({ activeSessionId: nextActive, openSessionIds: nextOpen }: DockLayoutSessions) => {
    setActiveSessionId((prev) => (prev === nextActive ? prev : nextActive));
    setOpenSessionIds((prev) =>
      prev.length === nextOpen.length && prev.every((id, i) => id === nextOpen[i]) ? prev : nextOpen,
    );
  }, []);
  const minimizeOpenViews = useCallback(() => {
    minimizeViews();
    setRightPaneOpen(true);
  }, []);
  const openViewsSidebar = useMemo(
    () => ({
      views,
      activeViewId,
      onActivate: activateView,
      onClose: closeView,
      onNewBrowser: () => openBrowserView({ kind: "url", url: "https://github.com" }, { newTab: true }),
      onCloseAll: closeAllViews,
    }),
    [views, activeViewId],
  );
  const sessionShellActions = useMemo<SessionRecoveryShellActions>(
    () => ({
      openFile: (target, scope) => openFileView(target, scope),
      openUrl: (url) => openBrowserView({ kind: "url", url }),
      openLocalHtml: (target, scope) =>
        openBrowserView({ kind: "local_html", workspaceId: scope.workspaceId, sessionId: scope.sessionId, path: target.path }),
      registerGlossaryTerm: onRegisterGlossaryTerm,
      openProviderSettings,
      openPeerGroupSettings,
      openRebindWorkspace: setRebindWorkspaceId,
    }),
    [onRegisterGlossaryTerm, openProviderSettings, openPeerGroupSettings],
  );

  // keybindStore の全操作をここで一元的に振り分ける。`attention.*` / `fileViewer.*` は各画面が自前で判定する。
  const shortcutsRef = useRef<Partial<Record<KeybindActionId, () => void>>>({});
  shortcutsRef.current = {
    "view.sessions": () => store.setActiveView("dock"),
    "view.canvas": () => store.setActiveView("canvas"),
    "view.inbox": () => store.setActiveView("inbox"),
    "pane.toggleLeft": () => onSidebarOpenChange(!sidebarOpen),
    "pane.toggleRight": toggleRightPane,
    // 再接続後のハイドレーションは既存セッションの未送信ドラフトを保持する。
    "app.reload": () => connection.reconnect(),
    "session.new": () =>
      requestNewSession(activeId && workspaces[activeId] && !workspaces[activeId].is_scratch ? activeId : null),
    "search.focusSidebar": () => {
      if (!sidebarOpen) onSidebarOpenChange(true);
      focusWhenReady(".sidebar .nx-sb-header input[type='search']");
    },
    "search.focusMessages": () => {
      if (!sidebarOpen) onSidebarOpenChange(true);
      focusWhenReady(".sidebar .search-form input[type='search']");
    },
    "modal.settings": () => onModal({ kind: "settings" }),
    "modal.harness": () => onModal({ kind: "harness" }),
    "modal.usage": () => onModal({ kind: "usage" }),
    "modal.github": () => onModal({ kind: "github" }),
    "modal.resources": () => onModal({ kind: "resources" }),
    "composer.toggleMarkdown": () => setComposerInputMode(composerInputMode === "raw" ? "markdown_live" : "raw"),
    ...(activeId ? { "modal.remoteTools": () => onModal({ kind: "remoteTools" }) } : {}),
    ...(dockWorkspaceId && activeView === "dock"
      ? {
          "pane.splitRight": () => dockRef.current?.splitActivePane("horizontal"),
          "pane.splitDown": () => dockRef.current?.splitActivePane("vertical"),
          "pane.closeActive": () => dockRef.current?.closeActivePane(),
        }
      : {}),
  };
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      // モーダル表示中は背後のワークベンチ操作（分割ペインを閉じる等）を発火させない。
      if (event.defaultPrevented || document.querySelector('[aria-modal="true"]')) return;
      const combo = comboFromEvent(event);
      if (!combo) return;
      const keybinds = getKeybinds();
      const shortcuts = shortcutsRef.current;
      const action = KEYBIND_ACTIONS.find(
        (item) => keybinds[item.id] === combo && shortcuts[item.id] && scopeAllows(item.scope, event.target),
      );
      if (!action) return;
      event.preventDefault();
      shortcuts[action.id]?.();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  const loading = <div className="panel-placeholder">{t("dock.loading")}</div>;
  const handled = useCallback(
    (nonce: number) => setOpenRequest((prev) => (prev?.nonce === nonce ? null : prev)),
    [],
  );
  const closeModal = useCallback(() => onModal(null), [onModal]);
  const openImported = useCallback(
    (workspaceId: string, sessionId: string) => {
      onModal(null);
      openSession(workspaceId, sessionId);
    },
    [onModal, openSession],
  );
  const workspaceList = useMemo(() => workspaceOrder.map((id) => workspaces[id]).filter(Boolean), [workspaceOrder, workspaces]);

  const settingsModal = modal?.kind === "settings" ? modal : null;
  const glossaryTab = useMemo<GlossaryModalRequest>(() => {
    const request = settingsModal?.glossaryRequest;
    if (settingsModal?.glossary) return settingsModal.glossary;
    return request ? { tab: "custom", term: request.term, contextExcerpt: request.contextExcerpt } : DEFAULT_GLOSSARY_TAB;
  }, [settingsModal]);

  const renderModal = () => {
    switch (modal?.kind) {
      case "settings": {
        const glossaryRequest = modal.glossaryRequest;
        const settingsKey = `${modal.tab ?? ""}:${glossaryTab.tab}:${glossaryTab.term ?? ""}`;
        return (
          <ErrorBoundary scope="panel" resetKey={settingsKey} dialogLabel={t("settings.title")} onClosePanel={closeModal}>
            <SettingsModal
              key={settingsKey}
              onClose={closeModal}
              initialTab={modal.tab}
              initialGlossaryRequest={glossaryRequest}
              theme={theme}
              onThemeChange={onThemeChange}
              composerInputMode={composerInputMode}
              onComposerInputModeChange={setComposerInputMode}
              renderKeybindingsTab={() => (
                <Suspense fallback={null}>
                  <KeybindingsSettingsPanel />
                </Suspense>
              )}
              renderGlossaryTab={() => (
                <EmbeddedTab>
                  <GlossaryModal request={glossaryTab} onClose={noop} />
                </EmbeddedTab>
              )}
              renderRemoteAccessTab={() => (
                <EmbeddedTab>
                  <RemoteSettingsModal onClose={noop} />
                </EmbeddedTab>
              )}
              renderImportTab={() => (
                <EmbeddedTab>
                  <SessionImportModal onClose={noop} onOpenSession={openImported} />
                </EmbeddedTab>
              )}
              renderAboutTab={() => (
                <EmbeddedTab>
                  <AboutNoticesModal
                    onClose={noop}
                    onOpenUpdater={() => {
                      onModal(null);
                      onOpenUpdater();
                    }}
                  />
                </EmbeddedTab>
              )}
              onOpenImportedSession={openImported}
              onOpenUpdater={onOpenUpdater}
            />
          </ErrorBoundary>
        );
      }
      case "harness":
        return <HarnessSettingsModal workspaceId={activeId} onClose={closeModal} />;
      case "usage":
        return (
          <UsageModal
            workspace={activeId ? (workspaces[activeId] ?? null) : null}
            activeSessionId={localSession?.session_id ?? null}
            rpc={connection.callRpc}
            onClose={closeModal}
          />
        );
      case "github":
        return (
          <GithubModal
            workspaces={workspaceList}
            initialWorkspaceId={activeId}
            rpc={connection.callRpc}
            onRequestNewSession={requestSessionCreate}
            onOpenUrl={(url) => {
              closeModal();
              openBrowserView({ kind: "url", url });
            }}
            onClose={closeModal}
          />
        );
      case "remoteTools":
        return activeId ? (
          <RemoteToolsModal
            workspaceId={activeId}
            initialTab={modal.tab}
            onClose={closeModal}
            onOpenInbox={(attentionId) => {
              onModal(null);
              openInbox(attentionId);
            }}
          />
        ) : null;
      default:
        return null;
    }
  };

  return (
    <div className="workbench">
      {sidebarOpen && (
        <>
          <Suspense fallback={null}>
            <Sidebar
              onOpen={open}
              onOpenGlossary={openGlossary}
              onOpenSplit={(workspaceId, sessionId, direction) =>
                open(workspaceId, { kind: "session", sessionId }, direction === "right" ? "split-right" : "split-down")
              }
              onOpenRemoteTool={(tab) => onModal({ kind: "remoteTools", tab })}
              onNewScratchSession={() => requestNewSession(null)}
              activeSessionId={activeSessionKey}
              openSessionIds={openSessionIds}
              peerGroup={peerGroup}
              onManagePeerGroup={openPeerGroupSettings}
              onNewPeerSession={(peerId) => setNewSession({ targetPeerId: peerId })}
              onOpenProviderSettings={openProviderSettings}
              onRebindWorkspace={setRebindWorkspaceId}
            />
          </Suspense>
          <button
            type="button"
            className="drawer-backdrop"
            aria-label={t("mobileNav.closeDrawer")}
            onClick={() => onSidebarOpenChange(false)}
          />
        </>
      )}
      <main className="dock-area">
        <Notice snapshot={snapshot} />
        <BackgroundViewLayer view="dock" hidden={activeView !== "dock"}>
          {dockWorkspaceId ? (
            <Suspense fallback={loading}>
              <WorkspaceDockView
                key={dockWorkspaceId}
                ref={dockRef}
                workspaceId={dockWorkspaceId}
                openRequest={openRequest}
                onOpenHandled={handled}
                onOpenInbox={openInbox}
                sessionShellActions={sessionShellActions}
                onLayoutSessionsChange={syncLayoutSessions}
              />
            </Suspense>
          ) : (
            <div className="panel-placeholder">
              <h2>{t("dock.noWorkspaceTitle")}</h2>
              <p className="muted">{t("dock.noWorkspaceBody")}</p>
              <div className="panel-placeholder-actions" style={{ display: "flex", gap: "8px", flexWrap: "wrap", justifyContent: "center" }}>
                <button type="button" className="button primary" onClick={() => requestNewSession(null)}>
                  <Icon name="plus" />
                  {t("sidebar.newScratchSession")}
                </button>
                <button type="button" className="button" onClick={() => onModal({ kind: "settings", tab: "import" })}>
                  <Icon name="import" />
                  {t("dock.importCta")}
                </button>
              </div>
            </div>
          )}
        </BackgroundViewLayer>
        {activeView === "canvas" && (
          <BackgroundViewLayer view="canvas">
            {activeId ? (
              <Suspense fallback={loading}>
                <WorkflowCanvasView
                  key={activeId}
                  workspaceId={activeId}
                  activeSessionId={localSession?.session_id ?? null}
                  onOpenInbox={openInbox}
                  onOpenSession={openSession}
                />
              </Suspense>
            ) : (
              <div className="panel-placeholder">
                <h2>{t("dock.noWorkspaceTitle")}</h2>
              </div>
            )}
          </BackgroundViewLayer>
        )}
        {activeView === "inbox" && (
          <BackgroundViewLayer view="inbox">
            <Suspense fallback={loading}>
              <TriageInboxView focusAttentionId={inboxFocus} onOpenSession={openSession} />
            </Suspense>
          </BackgroundViewLayer>
        )}
      </main>
      {rightOpen && (
        <InspectorPane
          workspaceId={activeSession?.workspace_id ?? activeId}
          activeSessionId={activeSessionKey}
          onOpen={open}
          onNewSession={requestSessionCreate}
        />
      )}
      {newSession && (
        <Suspense fallback={null}>
          <SessionCreateModal
            initialWorkspaceId={newSession.workspaceId}
            initialWorktreePath={newSession.worktreePath}
            initialTitle={newSession.title}
            targetPeerId={newSession.targetPeerId}
            onClose={() => setNewSession(null)}
            onOpenProviderSettings={() => {
              setNewSession(null);
              openProviderSettings();
            }}
            onCreated={(session) => {
              setNewSession(null);
              openSession(session.workspace_id, session.session_id);
            }}
          />
        </Suspense>
      )}
      <Suspense fallback={null}>{renderModal()}</Suspense>
      {rebindWorkspace && (
        <Suspense fallback={null}>
          <WorkspaceRebindModal workspace={rebindWorkspace} onClose={() => setRebindWorkspaceId(null)} />
        </Suspense>
      )}
      {openView?.kind === "file" && (
        <Suspense fallback={null}>
          <FileViewerModal
            key={openView.id}
            rpc={connection.callRpc}
            workspaceId={openView.scope.workspaceId}
            sessionId={openView.scope.sessionId}
            workspaceRoot={openView.scope.workspaceRoot}
            initialTarget={openView.target}
            onClose={() => closeView(openView.id)}
            onMinimize={minimizeOpenViews}
            openViews={openViewsSidebar}
            onOpenHtmlInBrowser={(target) =>
              openBrowserView({
                kind: "local_html",
                workspaceId: openView.scope.workspaceId,
                sessionId: openView.scope.sessionId,
                path: target.path,
              })
            }
          />
        </Suspense>
      )}
      {openView?.kind === "browser" && (
        <Suspense fallback={null}>
          <IntegratedBrowserModal
            source={
              openView.source.kind === "url" ? { kind: "url", url: openView.currentUrl ?? openView.source.url } : openView.source
            }
            rpc={connection.callRpc}
            onClose={() => closeView(openView.id)}
            onMinimize={minimizeOpenViews}
            openViews={openViewsSidebar}
            onUrlChange={(url) => updateBrowserViewMeta(openView.id, { currentUrl: url })}
          />
        </Suspense>
      )}
      <Suspense fallback={null}>
        <MobileNav
          drawerOpen={sidebarOpen}
          onToggleDrawer={() => onSidebarOpenChange(!sidebarOpen)}
          onModal={onModal}
          onOpenUpdater={onOpenUpdater}
        />
      </Suspense>
    </div>
  );
}

interface SelectionMenuState {
  x: number;
  y: number;
  text: string;
  glossary: SelectionGlossaryCandidate | null;
  sessionId?: string;
}

interface AppProps {
  connection: DaemonConnection;
  /** 起動 URL の `#pair=<token>` から回収したペアリングトークン。 */
  pairingToken?: string | null;
  initialAttentionId?: string | null;
}

/**
 * カード不透明度 CSS 変数の同期だけを購読する極小コンポーネント。
 * 背景画像スライダー等の無関係な外観更新で `App` ツリー全体が再描画されないよう分離する。
 */
function CardOpacitySync() {
  const appearance = useAppearanceSettings();
  useEffect(() => {
    applyCardOpacityVars(appearance);
  }, [appearance]);
  return null;
}

/**
 * アプリシェル。初期ハイドレーション前は `nexumd` 接続状態を、完了後はワークベンチを表示する。
 *
 * トップバーは高さ 40px の単一行で、左にビュー切替、中央にウィンドウドラッグ用の余白、右にツール群を置く。
 * ペアリングトークンを受け取った場合と、同一オリジン Cookie モードで未認証になった場合（端末失効を含む）は
 * 遅延ロードの遠隔認証画面を表示し、認証完了後に再接続する。
 * 入力欄以外ではブラウザ標準の右クリックメニューを抑止し、選択テキストにはアプリ独自のメニューを出す。
 * 初回フレームは Dock の遅延ロードを待たずに描画し、ブートストラップ解決後の rAF で `notifyUiReady` を通知する。
 */
export function App({ connection, pairingToken = null, initialAttentionId = null }: AppProps) {
  const { t } = useTranslation();
  const snapshot = useSyncExternalStore(connection.subscribe, connection.getStateSnapshot);
  const store = useMemo(() => new CoreStore(connection.callRpc), [connection]);
  const sync = useSyncExternalStore(store.subscribe, () => store.getState().connectionStatus);
  const hydrated = useSyncExternalStore(store.subscribe, () => store.getState().hydrated);
  const [theme, setTheme] = useState(storedTheme);
  const [sidebarOpen, setSidebarOpen] = useState(() => !isMobileViewport() && getRightPanePrefs().leftOpen);
  const { rightOpen } = useRightPanePrefs();
  const [closeConfirmOpen, setCloseConfirmOpen] = useState(false);
  const [windowBridge] = useState(customTitlebarBridge);
  const [pendingPairing, setPendingPairing] = useState(pairingToken);
  const [modal, setModal] = useState<AppModal | null>(null);
  const [updateOpen, setUpdateOpen] = useState(false);
  const [selectionMenu, setSelectionMenu] = useState<SelectionMenuState | null>(null);
  const keybinds = useKeybindStore();
  const openViewsState = useOpenViewsStore();
  const minimizedViewCount = openViewsState.minimized ? openViewsState.views.length : 0;
  // 設定モーダルのアプリ情報タブも更新確認を行うため、開いている間は自動確認を止める。
  useAutoUpdateCheck({ paused: updateOpen || modal?.kind === "settings" });
  const [attentionId, setAttentionId] = useState(initialAttentionId);
  const consumeAttention = useCallback(() => setAttentionId(null), []);
  const glossary = glossaryStoreFor(connection);
  const remoteGate =
    pendingPairing !== null || (snapshot.status === "unauthorized" && isCookieMode(snapshot.config));
  // 再認証画面へ移ったら開いていたモーダルを閉じ、認証後に再表示させない。
  useEffect(() => {
    if (!remoteGate) return;
    setModal(null);
    setSelectionMenu(null);
    glossary.closeModal();
    // ネイティブ子 WebView が認証画面の上に残らないよう、開いているビューもすべて閉じる。
    closeAllViews();
  }, [remoteGate, glossary]);
  const { bootstrapReady } = snapshot;
  const coreValue = useMemo(() => ({ store, connection }), [store, connection]);
  const workbenchReady = hydrated && !remoteGate;
  // 起動失敗・タイムアウト後は再接続中もスプラッシュへ戻さず、診断付きの接続状態ページを維持する。
  const [startupFallback, setStartupFallback] = useState(false);
  const startupFailed =
    (snapshot.status !== "connecting" && snapshot.status !== "connected") || sync === "error";
  const isStartupPhase = !hydrated && !remoteGate && !startupFallback && !startupFailed;
  useEffect(() => {
    if (hydrated || remoteGate || startupFallback) return;
    if (startupFailed) {
      setStartupFallback(true);
      return;
    }
    const timer = setTimeout(() => setStartupFallback(true), STARTUP_SPLASH_TIMEOUT_MS);
    return () => clearTimeout(timer);
  }, [hydrated, remoteGate, startupFallback, startupFailed]);

  // モバイルのドロワー開閉はデスクトップ幅の左ペイン設定へ保存しない。
  const changeSidebarOpen = useCallback((open: boolean) => {
    setSidebarOpen(open);
    if (!isMobileViewport()) setLeftPaneOpen(open);
  }, []);

  const changeTheme = useCallback((next: Theme) => {
    applyTheme(next);
    setTheme(next);
  }, []);

  useEffect(() => subscribeCloseRequested(() => setCloseConfirmOpen(true)), []);

  // 通知音の合成処理は初期バンドルから外し、最初に鳴らす時に読み込む。
  useEffect(
    () =>
      store.subscribeLiveEvents((event) => {
        const kind = soundKindFor(event);
        if (kind) void import("./sound/soundSynth").then((m) => m.playNotificationSound(kind));
      }),
    [store],
  );

  const onTitlebarMouseDown = (event: MouseEvent<HTMLElement>) => {
    if (!windowBridge || event.button !== 0) return;
    if (event.target instanceof Element && event.target.closest(TITLEBAR_INTERACTIVE)) return;
    if (event.detail === 2) void windowBridge.toggleMaximize().catch(() => {});
    else void windowBridge.startDragging().catch(() => {});
  };

  /**
   * 子の独自メニューが処理済みのものと入力欄は既定動作に任せ、選択テキストにはアプリ独自のメニューを出し、
   * それ以外（空白・ヘッダ・ボタン・Canvas 背景・モーダル余白）では標準メニューを抑止する。
   */
  const onContextMenu = (event: MouseEvent<HTMLElement>) => {
    if (event.defaultPrevented) return;
    if (event.target instanceof HTMLElement && event.target.isContentEditable) return;
    if (event.target instanceof Element && event.target.closest(NATIVE_CONTEXT_MENU)) return;
    event.preventDefault();
    const selection = window.getSelection();
    const text = selection && !selection.isCollapsed ? selection.toString() : "";
    if (!selection || !text.trim()) return;
    const anchor = selection.anchorNode;
    const anchorElement = anchor instanceof Element ? anchor : (anchor?.parentElement ?? null);
    const timeline = anchorElement?.closest<HTMLElement>(".timeline") ?? null;
    const menu: SelectionMenuState = { x: event.clientX, y: event.clientY, text, glossary: null };
    if (!timeline || selection.rangeCount === 0) {
      setSelectionMenu(menu);
      return;
    }
    // 辞書登録候補は右クリック時点の選択範囲で確定し、メニュー表示中の選択変更や再描画に影響されないようにする。
    const range = selection.getRangeAt(0).cloneRange();
    const snapshot = { isCollapsed: false, rangeCount: 1, getRangeAt: () => range, toString: () => text };
    const sessionId = timeline.closest<HTMLElement>("[data-session-id]")?.dataset.sessionId;
    void import("./components/SelectionContextMenu").then(({ captureSelectionGlossary }) =>
      setSelectionMenu({ ...menu, glossary: captureSelectionGlossary(snapshot, timeline, t), sessionId }),
    );
  };

  // 辞書タブは開いた時点の辞書ストアの文脈を登録先の初期値にするため、先に文脈を切り替える。
  // ピア由来の `peer::...` ID は自端末の辞書スコープに使えないため、除外して自端末の文脈へ戻す。
  const registerGlossaryTerm = useCallback(
    (request: SettingsGlossaryRequest) => {
      const { workspaceId, projectId, sessionId, ...rest } = request;
      const local: SettingsGlossaryRequest = {
        ...rest,
        ...(workspaceId && !isPeerScopedId(workspaceId) ? { workspaceId } : {}),
        ...(projectId && !isPeerScopedId(projectId) ? { projectId } : {}),
        ...(sessionId && !isPeerScopedId(sessionId) ? { sessionId } : {}),
      };
      void glossary.setContext({
        workspaceId: local.workspaceId ?? store.getState().activeWorkspaceId,
        projectId: local.projectId ?? null,
        sessionId: local.sessionId ?? null,
      });
      setModal({ kind: "settings", tab: "glossary", glossaryRequest: local });
    },
    [glossary, store],
  );

  const closeSelectionMenu = useCallback(() => setSelectionMenu(null), []);
  const registerSelection = useCallback(() => {
    if (!selectionMenu?.glossary) return;
    const { term, contextExcerpt } = selectionMenu.glossary;
    const session = selectionMenu.sessionId ? store.getState().sessions[selectionMenu.sessionId] : undefined;
    registerGlossaryTerm({
      term,
      contextExcerpt,
      ...(session ? { workspaceId: session.workspace_id, sessionId: session.session_id } : {}),
      ...(session?.project_id ? { projectId: session.project_id } : {}),
    });
  }, [selectionMenu, registerGlossaryTerm, store]);

  useEffect(() => {
    connection.setSyncHandler(store);
    connection.start();
    return () => {
      connection.stop();
      connection.setSyncHandler(null);
    };
  }, [connection, store]);

  useEffect(() => {
    if (!bootstrapReady) return;
    const frame = requestAnimationFrame(() => notifyUiReady());
    return () => cancelAnimationFrame(frame);
  }, [bootstrapReady]);

  useEffect(() => {
    const subscribeWarm = window.__NEXUM_ON_WARM_SHOWN__;
    if (typeof subscribeWarm !== "function") return;
    const pendingCancels = new Set<() => void>();
    const unsubscribe = subscribeWarm(({ reopenSeq, hiddenBench }) => {
      void connection.resyncBootstrap();
      if (hiddenBench === true) {
        let cancel: () => void;
        const timer = setTimeout(() => {
          pendingCancels.delete(cancel);
          notifyWarmReady(reopenSeq);
        }, 0);
        cancel = () => clearTimeout(timer);
        pendingCancels.add(cancel);
      } else {
        let cancel: () => void;
        const frame = requestAnimationFrame(() => {
          pendingCancels.delete(cancel);
          notifyWarmReady(reopenSeq);
        });
        cancel = () => cancelAnimationFrame(frame);
        pendingCancels.add(cancel);
      }
    });
    return () => {
      unsubscribe();
      for (const cancel of pendingCancels) cancel();
      pendingCancels.clear();
    };
  }, [connection]);

  const authenticated = useCallback(() => {
    setPendingPairing(null);
    connection.reconnect();
  }, [connection]);

  return (
    <CoreProvider value={coreValue}>
      <CardOpacitySync />
      <ErrorBoundary scope="app" onResetConnection={() => connection.reconnect()}>
        <div className="shell" onContextMenu={onContextMenu}>
          {isStartupPhase ? (
            <StartupSplash onTitlebarMouseDown={onTitlebarMouseDown} />
          ) : (
            <header className="topbar" data-titlebar={windowBridge?.platform} onMouseDown={onTitlebarMouseDown}>
              <div className="topbar-left">
                {hydrated && (
                  <button
                    type="button"
                    className="icon-button ghost"
                    aria-label={t("header.toggleSidebar")}
                    title={shortcutTitle(t("header.toggleSidebar"), keybinds["pane.toggleLeft"])}
                    aria-pressed={sidebarOpen}
                    onClick={() => changeSidebarOpen(!sidebarOpen)}
                  >
                    <Icon name="sidebar" />
                  </button>
                )}
                <LogoMark />
                <span className="brand-name">{brand.appName}</span>
                <span className="badge mono">v{brand.version}</span>
                {hydrated && <ViewSwitcher />}
              </div>
              <div className="topbar-drag-spacer" aria-hidden="true" />
              <div className="topbar-actions">
                <UpdatePill onOpen={() => setUpdateOpen(true)} />
                <StatusPill status={snapshot.status} sync={sync} />
                {workbenchReady && <HarnessButton onOpen={() => setModal({ kind: "harness" })} />}
                {workbenchReady && (
                  <TopbarIconButton
                    icon="github"
                    label={t("githubModal.open")}
                    className="topbar-tool"
                    onClick={() => setModal({ kind: "github" })}
                  />
                )}
                {workbenchReady && (
                  <TopbarIconButton
                    icon="barChart"
                    label={t("usageModal.open")}
                    className="topbar-tool"
                    onClick={() => setModal({ kind: "usage" })}
                  />
                )}
                {!remoteGate && (hydrated || snapshot.status === "connected") && (
                  <TopbarIconButton
                    icon="activity"
                    label={t("resourceMonitor.open")}
                    className="topbar-tool resource-monitor-button"
                    onClick={() => setModal({ kind: "resources" })}
                  />
                )}
                {workbenchReady && (
                  <TopbarIconButton icon="settings" label={t("settings.openSettings")} onClick={() => setModal({ kind: "settings" })} />
                )}
                {workbenchReady && (
                  <button
                    type="button"
                    className="icon-button ghost"
                    aria-label={t("rightPane.toggleRightPane")}
                    title={shortcutTitle(t("rightPane.toggleRightPane"), keybinds["pane.toggleRight"])}
                    aria-pressed={rightOpen}
                    onClick={toggleRightPane}
                  >
                    <Icon name="sidebarRight" />
                    {minimizedViewCount > 0 && (
                      <span className="nx-top-badge" role="status" aria-label={t("openViews.minimizedCountBadge", { count: minimizedViewCount })}>
                        {minimizedViewCount}
                      </span>
                    )}
                  </button>
                )}
              </div>
              {windowBridge && windowBridge.platform !== "macos" && <WindowControls bridge={windowBridge} />}
            </header>
          )}
          {isStartupPhase ? null : remoteGate ? (
            <Suspense fallback={<div className="panel-placeholder">{t("dock.loading")}</div>}>
              <RemoteAuthGate
                pairingToken={pendingPairing}
                revoked={Boolean(snapshot.deviceRevoked)}
                onAuthenticated={authenticated}
              />
            </Suspense>
          ) : hydrated ? (
            <Workbench
              snapshot={snapshot}
              sidebarOpen={sidebarOpen}
              onSidebarOpenChange={changeSidebarOpen}
              modal={modal}
              onModal={setModal}
              onOpenUpdater={() => setUpdateOpen(true)}
              theme={theme}
              onThemeChange={changeTheme}
              onRegisterGlossaryTerm={registerGlossaryTerm}
              initialAttentionId={attentionId}
              onInitialAttentionConsumed={consumeAttention}
              overlayOpen={closeConfirmOpen || updateOpen}
            />
          ) : (
            <StatusPage connection={connection} />
          )}
          {modal?.kind === "resources" && (
            <Suspense fallback={null}>
              <ResourceMonitorModal onClose={() => setModal(null)} />
            </Suspense>
          )}
          {selectionMenu && (
            <Suspense fallback={null}>
              <SelectionContextMenu
                x={selectionMenu.x}
                y={selectionMenu.y}
                text={selectionMenu.text}
                glossary={selectionMenu.glossary}
                onRegister={registerSelection}
                onClose={closeSelectionMenu}
              />
            </Suspense>
          )}
          {closeConfirmOpen && (
            <Suspense fallback={null}>
              <CloseConfirmModal onClose={() => setCloseConfirmOpen(false)} />
            </Suspense>
          )}
          {updateOpen && (
            <Suspense fallback={null}>
              <UpdateModal initialSnapshot={getUpdaterSnapshot()} onClose={() => setUpdateOpen(false)} />
            </Suspense>
          )}
        </div>
      </ErrorBoundary>
    </CoreProvider>
  );
}
