import type { DaemonEvent, GlossaryScopeTarget } from "@nexum/rpc-types";
import brand from "virtual:nexum-brand";
import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useState,
  useSyncExternalStore,
  type MouseEvent,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import { ViewBackgroundLayer } from "./appearance/ViewBackgroundLayer";
import { activeBackgroundSlot, useAppearanceSettings, type BackgroundView } from "./appearance/appearanceStore";
import { Icon } from "./components/icons";
import { MobileNav } from "./components/MobileNav";
import { Sidebar } from "./components/Sidebar";
import {
  CoreProvider,
  CoreStore,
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
import { getUpdaterSnapshot, shouldShowUpdatePill, updatePillLabel, useAutoUpdateCheck, useUpdater } from "./desktop-updater";
import { glossaryStoreFor, useGlossaryStore } from "./glossary/glossaryStore";
import { LANGUAGES } from "./i18n";
import {
  getRightPanePrefs,
  setLeftPaneOpen,
  setRightPaneOpen,
  toggleRightPane,
  useRightPanePrefs,
} from "./right-pane/rightPanePrefs";
import type { NewSessionRequest, RightPaneActions } from "./right-pane/types";
import { playNotificationSound, type SoundKind } from "./sound/soundSynth";
import { applyTheme, storedTheme, type Theme } from "./theme";
import { notifyUiReady, notifyWarmReady } from "./ui-ready";
import type { DockOpenRequest, DockPanelRef } from "./views/dockTypes";

const WorkspaceDockView = lazy(() => import("./views/WorkspaceDockView"));
const WorkflowCanvasView = lazy(() => import("./views/WorkflowCanvasView"));
const TriageInboxView = lazy(() => import("./views/TriageInboxView"));
const HarnessStudioView = lazy(() => import("./views/HarnessStudioView"));
const RemoteAuthGate = lazy(() => import("./views/RemoteAuthGate"));
const RemoteSettingsModal = lazy(() => import("./views/RemoteSettingsModal"));
const SessionImportModal = lazy(() => import("./views/SessionImportModal"));
const AboutNoticesModal = lazy(() => import("./components/AboutNoticesModal"));
const UpdateModal = lazy(() => import("./components/UpdateModal"));
const ResourceMonitorModal = lazy(() => import("./components/ResourceMonitorModal"));
const GlossaryModal = lazy(() => import("./glossary/GlossaryModal"));
const RightInspectorPane = lazy(() => import("./right-pane/RightInspectorPane"));
const SettingsModal = lazy(() => import("./settings/SettingsModal"));
const CloseConfirmModal = lazy(() => import("./desktop-close/CloseConfirmModal"));
const SessionCreateModal = lazy(() => import("./components/SessionCreateModal"));

/** トップバー・サイドバー・モバイルナビから開く遅延ロードのモーダル。 */
export type AppModal = "remote" | "import" | "resources" | "settings";

const MOBILE_QUERY = "(max-width: 767px)";

function isMobileViewport(): boolean {
  return window.matchMedia?.(MOBILE_QUERY).matches === true;
}

const VIEWS: ActiveView[] = ["dock", "canvas", "inbox"];
const VIEW_KEYS: Record<string, ActiveView> = { Digit1: "dock", Digit2: "canvas", Digit3: "inbox" };

function isEditableTarget(target: EventTarget | null): boolean {
  return (
    target instanceof HTMLElement &&
    (target.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName))
  );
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

function LogoMark() {
  return (
    <svg className="logo" viewBox="0 0 24 24" aria-hidden="true">
      <circle cx="6" cy="6" r="2.5" />
      <circle cx="18" cy="6" r="2.5" />
      <circle cx="12" cy="18" r="2.5" />
      <path d="M8 7.5 10.8 16M16 7.5 13.2 16M8.5 6h7" />
    </svg>
  );
}

function ThemeIcon({ theme }: { theme: Theme }) {
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true">
      {theme === "dark" ? (
        <path d="M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5Z" />
      ) : (
        <>
          <circle cx="12" cy="12" r="4" />
          <path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" />
        </>
      )}
    </svg>
  );
}

function StatusPill({ status, sync }: { status: ConnectionStatus; sync: SyncStatus }) {
  const { t } = useTranslation();
  const shown = status === "connected" && (sync === "hydrating" || sync === "replaying") ? "syncing" : status;
  return (
    <span className="status-pill" data-status={shown} role="status">
      <span className="status-dot" aria-hidden="true" />
      <span className="status-daemon">{brand.daemonName}</span>
      {t(`status.${shown}`)}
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
      {label}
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
          <p className="mono">{snapshot.lastError}</p>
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
      <p className="mono">{error}</p>
      <div>
        <button type="button" className="button" onClick={() => connection.reconnect()}>
          {t("notice.hydrationRetry")}
        </button>
      </div>
    </section>
  );
}

/** 初期ハイドレーション前に表示するデーモン接続状態ページ。 */
function StatusPage({ connection, snapshot }: { connection: DaemonConnection; snapshot: ConnectionSnapshot }) {
  const { t, i18n } = useTranslation();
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
                {snapshot.lastError ?? unknown}
              </Field>
            </dl>
          </section>
        </div>
      </main>
    </div>
  );
}

function WorkspacePicker() {
  const { t } = useTranslation();
  const { store } = useCore();
  const workspaces = useCoreState((s) => s.workspaces);
  const order = useCoreState((s) => s.workspaceOrder);
  const activeId = useCoreState((s) => s.activeWorkspaceId);
  return (
    <select
      className="workspace-picker"
      aria-label={t("header.workspace")}
      value={activeId ?? ""}
      disabled={order.length === 0}
      onChange={(e) => store.setActiveWorkspace(e.target.value)}
    >
      {order.length === 0 && <option value="">{t("header.noWorkspace")}</option>}
      {order.map((id) => (
        <option key={id} value={id}>
          {workspaces[id].name}
        </option>
      ))}
    </select>
  );
}

/** Dock / Canvas / Inbox の即時切替スイッチ。`Alt+1` / `Alt+2` / `Alt+3` でも切り替える（入力中は無効）。 */
function ViewSwitcher() {
  const { t } = useTranslation();
  const { store } = useCore();
  const activeView = useCoreState((s) => s.activeView);
  const pendingCount = useCoreState(selectPendingAttentionCount);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      const view = VIEW_KEYS[event.code];
      if (!view || !event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || event.isComposing || event.keyCode === 229) return;
      if (isEditableTarget(event.target)) return;
      event.preventDefault();
      store.setActiveView(view);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [store]);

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

/** Harness Studio の起動ボタン。実行中・ゲート待ちのワークフロー数を併記する。 */
function StudioButton() {
  const { t } = useTranslation();
  const { store } = useCore();
  const activeView = useCoreState((s) => s.activeView);
  const runCount = useCoreState(selectActiveWorkflowRunCount);
  return (
    <button
      type="button"
      className="button studio-button"
      aria-pressed={activeView === "studio"}
      onClick={() => store.setActiveView("studio")}
    >
      {t("harness.studio")}
      {runCount > 0 && (
        <span className="count-badge" aria-label={t("harness.activeRuns", { count: runCount })}>
          {runCount}
        </span>
      )}
    </button>
  );
}

interface InspectorPaneProps {
  workspaceId: string | null;
  activeSessionId: string | null;
  onOpen: (workspaceId: string, ref: DockPanelRef) => void;
  onNewSession: (request: NewSessionRequest) => void;
}

/** 右ペインへ選択中ワークスペースに絞り込んだ一覧と操作を渡す。開いている間だけ描画し、遅延チャンクもその時に読み込む。 */
function InspectorPane({ workspaceId, activeSessionId, onOpen, onNewSession }: InspectorPaneProps) {
  const { store, connection } = useCore();
  const workspaces = useCoreState((s) => s.workspaces);
  const worktreesByWorkspace = useCoreState((s) => s.worktreesByWorkspace);
  const ptys = useCoreState((s) => s.ptys);
  const sessionMap = useCoreState((s) => s.sessions);
  const runsByWorkspace = useCoreState((s) => s.workflowRunsByWorkspace);
  const terminals = useMemo(
    () => Object.values(ptys).filter((pty) => pty.info.workspace_id === workspaceId),
    [ptys, workspaceId],
  );
  const sessions = useMemo(
    () => Object.values(sessionMap).filter((session) => session.workspace_id === workspaceId),
    [sessionMap, workspaceId],
  );
  useEffect(() => {
    if (!workspaceId) return;
    void store.refreshWorktrees(workspaceId).catch(() => {});
    void store.refreshWorkflowRuns(workspaceId).catch(() => {});
  }, [store, workspaceId]);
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
        workspace={workspaceId ? (workspaces[workspaceId] ?? null) : null}
        activeSessionId={activeSessionId}
        worktrees={workspaceId ? (worktreesByWorkspace[workspaceId] ?? []) : []}
        terminals={terminals}
        sessions={sessions}
        workflowRuns={workspaceId ? (runsByWorkspace[workspaceId] ?? []) : []}
        rpc={connection.callRpc}
        actions={actions}
        onClose={() => setRightPaneOpen(false)}
      />
    </Suspense>
  );
}

interface WorkbenchProps {
  snapshot: ConnectionSnapshot;
  sidebarOpen: boolean;
  onSidebarOpenChange: (open: boolean) => void;
  modal: AppModal | null;
  onModal: (modal: AppModal | null) => void;
  onOpenUpdater: () => void;
  /** 起動 URL の `?view=triage&attention=<id>` で指定された要対応。開いた後に `onInitialAttentionConsumed` を呼ぶ。 */
  initialAttentionId: string | null;
  onInitialAttentionConsumed: () => void;
}

/**
 * サイドバーと 3 ビューからなるワークベンチ。
 *
 * Dock はビュー切替中もアンマウントせず `hidden` で隠し、PTY バッファ・WebSocket・分割状態を保持する。
 * Canvas・Inbox・Harness Studio は選択中だけ描画し、初回選択時に遅延チャンクを読み込む。
 * モバイル幅ではサイドバーをドロワーとして重ね、下部ナビゲーションを表示する。
 */
function Workbench({
  snapshot,
  sidebarOpen,
  onSidebarOpenChange,
  modal,
  onModal,
  onOpenUpdater,
  initialAttentionId,
  onInitialAttentionConsumed,
}: WorkbenchProps) {
  const { t } = useTranslation();
  const { store } = useCore();
  const activeId = useCoreState((s) => s.activeWorkspaceId);
  const activeView = useCoreState((s) => s.activeView);
  const { rightOpen } = useRightPanePrefs();
  const glossary = useGlossaryStore();
  const [openRequest, setOpenRequest] = useState<DockOpenRequest | null>(null);
  const [inboxFocus, setInboxFocus] = useState<string | null>(null);
  const [activeSessionId, setActiveSessionId] = useState<string | null>(null);
  const [newSession, setNewSession] = useState<NewSessionRequest | null>(null);
  const open = useCallback(
    (workspaceId: string, ref: DockPanelRef) => {
      // 引継ぎで別ワークスペースのセッションを開く場合も、その Dock をマウントしてからタブを開く。
      if (store.getState().activeWorkspaceId !== workspaceId) store.setActiveWorkspace(workspaceId);
      store.setActiveView("dock");
      setOpenRequest((prev) => ({ workspaceId, ref, nonce: (prev?.nonce ?? 0) + 1 }));
      if (ref.kind === "session") setActiveSessionId(ref.sessionId);
      if (isMobileViewport()) onSidebarOpenChange(false);
    },
    [store, onSidebarOpenChange],
  );
  // 選択中ワークスペースに属さない（切替・削除された）セッションは選択中として扱わない。
  const sessions = useCoreState((s) => s.sessions);
  const activeSession = activeSessionId && sessions[activeSessionId]?.workspace_id === activeId ? sessions[activeSessionId] : null;
  useEffect(() => {
    if (activeSessionId && !activeSession) setActiveSessionId(null);
  }, [activeSessionId, activeSession]);
  const activeProjectId = activeSession?.project_id ?? null;
  const activeSessionKey = activeSession?.session_id ?? null;
  useEffect(() => {
    void glossary.setContext({ workspaceId: activeId, projectId: activeProjectId, sessionId: activeSessionKey });
  }, [glossary, activeId, activeProjectId, activeSessionKey]);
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
  const openInbox = useCallback(
    (attentionId: string) => {
      setInboxFocus(attentionId);
      store.setActiveView("inbox");
    },
    [store],
  );
  useEffect(() => {
    if (activeView !== "inbox") setInboxFocus(null);
  }, [activeView]);
  useEffect(() => {
    if (!initialAttentionId) return;
    openInbox(initialAttentionId);
    onInitialAttentionConsumed();
  }, [initialAttentionId, openInbox, onInitialAttentionConsumed]);
  useEffect(() => subscribeOpenAttention(openInbox), [openInbox]);
  const loading = <div className="panel-placeholder">{t("dock.loading")}</div>;
  const handled = useCallback(
    (nonce: number) => setOpenRequest((prev) => (prev?.nonce === nonce ? null : prev)),
    [],
  );
  return (
    <div className="workbench">
      {sidebarOpen && (
        <>
          <Sidebar onOpen={open} onImport={() => onModal("import")} onOpenGlossary={openGlossary} />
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
          {activeId ? (
            <Suspense fallback={loading}>
              <WorkspaceDockView
                key={activeId}
                workspaceId={activeId}
                openRequest={openRequest}
                onOpenHandled={handled}
                onOpenInbox={openInbox}
              />
            </Suspense>
          ) : (
            <div className="panel-placeholder">
              <h2>{t("dock.noWorkspaceTitle")}</h2>
              <p className="muted">{t("dock.noWorkspaceBody")}</p>
              <button type="button" className="button primary" onClick={() => onModal("import")}>
                <Icon name="import" />
                {t("dock.importCta")}
              </button>
            </div>
          )}
        </BackgroundViewLayer>
        {activeView === "canvas" && (
          <BackgroundViewLayer view="canvas">
            {activeId ? (
              <Suspense fallback={loading}>
                <WorkflowCanvasView key={activeId} workspaceId={activeId} onOpenInbox={openInbox} />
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
              <TriageInboxView focusAttentionId={inboxFocus} />
            </Suspense>
          </BackgroundViewLayer>
        )}
        {activeView === "studio" && (
          <div className="workbench-layer" data-view="studio">
            {activeId ? (
              <Suspense fallback={loading}>
                <HarnessStudioView key={activeId} workspaceId={activeId} />
              </Suspense>
            ) : (
              <div className="panel-placeholder">
                <h2>{t("dock.noWorkspaceTitle")}</h2>
              </div>
            )}
          </div>
        )}
      </main>
      {rightOpen && (
        <InspectorPane workspaceId={activeId} activeSessionId={activeSessionKey} onOpen={open} onNewSession={setNewSession} />
      )}
      {newSession && (
        <Suspense fallback={null}>
          <SessionCreateModal
            initialWorkspaceId={newSession.workspaceId}
            initialWorktreePath={newSession.worktreePath}
            initialTitle={newSession.title}
            onClose={() => setNewSession(null)}
            onCreated={(session) => {
              setNewSession(null);
              open(session.workspace_id, { kind: "session", sessionId: session.session_id });
            }}
          />
        </Suspense>
      )}
      {(modal === "remote" || modal === "import") && (
        <Suspense fallback={null}>
          {modal === "remote" ? (
            <RemoteSettingsModal onClose={() => onModal(null)} />
          ) : (
            <SessionImportModal
              onClose={() => onModal(null)}
              onOpenSession={(workspaceId, sessionId) => {
                onModal(null);
                open(workspaceId, { kind: "session", sessionId });
              }}
            />
          )}
        </Suspense>
      )}
      <MobileNav
        drawerOpen={sidebarOpen}
        onToggleDrawer={() => onSidebarOpenChange(!sidebarOpen)}
        onModal={onModal}
        onOpenUpdater={onOpenUpdater}
      />
    </div>
  );
}

interface AppProps {
  connection: DaemonConnection;
  /** 起動 URL の `#pair=<token>` から回収したペアリングトークン。 */
  pairingToken?: string | null;
  initialAttentionId?: string | null;
}

/**
 * アプリシェル。初期ハイドレーション前は `nexumd` 接続状態を、完了後はワークベンチを表示する。
 *
 * ペアリングトークンを受け取った場合と、同一オリジン Cookie モードで未認証になった場合（端末失効を含む）は
 * 遅延ロードの遠隔認証画面を表示し、認証完了後に再接続する。
 * 初回フレームは Dock の遅延ロードを待たずに描画し、ブートストラップ解決後の rAF で `notifyUiReady` を通知する。
 */
export function App({ connection, pairingToken = null, initialAttentionId = null }: AppProps) {
  const { t, i18n } = useTranslation();
  const snapshot = useSyncExternalStore(connection.subscribe, connection.getSnapshot);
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
  const [aboutOpen, setAboutOpen] = useState(false);
  const [updateOpen, setUpdateOpen] = useState(false);
  useAutoUpdateCheck({ paused: updateOpen || aboutOpen });
  const [attentionId, setAttentionId] = useState(initialAttentionId);
  const consumeAttention = useCallback(() => setAttentionId(null), []);
  const glossary = glossaryStoreFor(connection);
  const glossaryModal = useSyncExternalStore(glossary.subscribe, () => glossary.getState().modal);
  const remoteGate =
    pendingPairing !== null || (snapshot.status === "unauthorized" && isCookieMode(snapshot.config));
  // 再認証画面へ移ったら開いていたモーダルを閉じ、認証後に再表示させない。
  useEffect(() => {
    if (!remoteGate) return;
    setModal(null);
    glossary.closeModal();
  }, [remoteGate, glossary]);
  const { bootstrapReady } = snapshot;
  const coreValue = useMemo(() => ({ store, connection }), [store, connection]);
  const workbenchReady = hydrated && !remoteGate;

  // モバイルのドロワー開閉はデスクトップ幅の左ペイン設定へ保存しない。
  const changeSidebarOpen = useCallback((open: boolean) => {
    setSidebarOpen(open);
    if (!isMobileViewport()) setLeftPaneOpen(open);
  }, []);

  useEffect(() => {
    if (!workbenchReady) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.code !== "KeyB" || !(event.ctrlKey || event.metaKey) || event.shiftKey) return;
      if (event.isComposing || event.keyCode === 229 || isEditableTarget(event.target)) return;
      event.preventDefault();
      if (event.altKey) toggleRightPane();
      else changeSidebarOpen(!sidebarOpen);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [workbenchReady, sidebarOpen, changeSidebarOpen]);

  useEffect(() => subscribeCloseRequested(() => setCloseConfirmOpen(true)), []);

  useEffect(
    () =>
      store.subscribeLiveEvents((event) => {
        const kind = soundKindFor(event);
        if (kind) playNotificationSound(kind);
      }),
    [store],
  );

  const onTitlebarMouseDown = (event: MouseEvent<HTMLElement>) => {
    if (!windowBridge || event.button !== 0) return;
    if (event.target instanceof Element && event.target.closest(TITLEBAR_INTERACTIVE)) return;
    if (event.detail === 2) void windowBridge.toggleMaximize().catch(() => {});
    else void windowBridge.startDragging().catch(() => {});
  };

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

  const toggleTheme = () => {
    const next: Theme = theme === "dark" ? "light" : "dark";
    applyTheme(next);
    setTheme(next);
  };

  return (
    <CoreProvider value={coreValue}>
      <div className="shell">
        <header
          className="topbar"
          data-titlebar={windowBridge?.platform}
          onMouseDown={onTitlebarMouseDown}
        >
          <div className="brand">
            {hydrated && (
              <button
                type="button"
                className="icon-button ghost"
                aria-label={t("header.toggleSidebar")}
                title={`${t("header.toggleSidebar")} (Ctrl/⌘+B)`}
                aria-pressed={sidebarOpen}
                onClick={() => changeSidebarOpen(!sidebarOpen)}
              >
                <Icon name="sidebar" />
              </button>
            )}
            <LogoMark />
            <span className="brand-name">{brand.appName}</span>
            <span className="badge mono">v{brand.version}</span>
            {hydrated && <WorkspacePicker />}
            {hydrated && <ViewSwitcher />}
            {hydrated && <StudioButton />}
          </div>
          <div className="topbar-actions">
            <UpdatePill onOpen={() => setUpdateOpen(true)} />
            {!remoteGate && (hydrated || snapshot.status === "connected") && (
              <button
                type="button"
                className="icon-button resource-monitor-button"
                aria-label={t("resourceMonitor.open")}
                title={t("resourceMonitor.open")}
                onClick={() => setModal("resources")}
              >
                <Icon name="activity" />
              </button>
            )}
            {workbenchReady && (
              <button
                type="button"
                className="button topbar-import"
                aria-label={t("sessionImport.open")}
                title={t("sessionImport.open")}
                onClick={() => setModal("import")}
              >
                <Icon name="import" />
                <span className="topbar-import-label">{t("sessionImport.open")}</span>
              </button>
            )}
            {workbenchReady && (
              <button
                type="button"
                className="icon-button"
                aria-label={t("glossary.open")}
                title={t("glossary.open")}
                onClick={() => glossary.openModal("settings")}
              >
                <Icon name="book" />
              </button>
            )}
            {workbenchReady && (
              <button
                type="button"
                className="icon-button"
                aria-label={t("remoteSettings.open")}
                title={t("remoteSettings.open")}
                onClick={() => setModal("remote")}
              >
                <Icon name="remote" />
              </button>
            )}
            <StatusPill status={snapshot.status} sync={sync} />
            <div className="segmented" role="group" aria-label={t("header.language")}>
              {LANGUAGES.map((lang) => (
                <button
                  key={lang}
                  type="button"
                  lang={lang}
                  aria-pressed={i18n.resolvedLanguage === lang}
                  onClick={() => void i18n.changeLanguage(lang)}
                >
                  {t(`language.${lang}`)}
                </button>
              ))}
            </div>
            <button
              type="button"
              className="icon-button"
              aria-label={t("header.aboutAndNotices")}
              title={t("header.aboutAndNotices")}
              onClick={() => setAboutOpen(true)}
            >
              <Icon name="info" />
            </button>
            <button
              type="button"
              className="icon-button"
              aria-label={t(theme === "dark" ? "header.themeToLight" : "header.themeToDark")}
              title={t(theme === "dark" ? "header.themeToLight" : "header.themeToDark")}
              onClick={toggleTheme}
            >
              <ThemeIcon theme={theme} />
            </button>
            {workbenchReady && (
              <button
                type="button"
                className="icon-button"
                aria-label={t("settings.openSettings")}
                title={t("settings.openSettings")}
                onClick={() => setModal("settings")}
              >
                <Icon name="settings" />
              </button>
            )}
            {workbenchReady && (
              <button
                type="button"
                className="icon-button ghost"
                aria-label={t("rightPane.toggleRightPane")}
                title={`${t("rightPane.toggleRightPane")} (Ctrl/⌘+Alt+B)`}
                aria-pressed={rightOpen}
                onClick={toggleRightPane}
              >
                <Icon name="sidebarRight" />
              </button>
            )}
          </div>
          {windowBridge && windowBridge.platform !== "macos" && <WindowControls bridge={windowBridge} />}
        </header>
        {remoteGate ? (
          <Suspense fallback={<div className="panel-placeholder">{t("dock.loading")}</div>}>
            <RemoteAuthGate
              pairingToken={pendingPairing}
              revoked={snapshot.lastError === "device_revoked"}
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
            initialAttentionId={attentionId}
            onInitialAttentionConsumed={consumeAttention}
          />
        ) : (
          <StatusPage connection={connection} snapshot={snapshot} />
        )}
        {aboutOpen && (
          <Suspense fallback={null}>
            <AboutNoticesModal
              onClose={() => setAboutOpen(false)}
              onOpenUpdater={() => {
                setAboutOpen(false);
                setUpdateOpen(true);
              }}
            />
          </Suspense>
        )}
        {modal === "resources" && (
          <Suspense fallback={null}>
            <ResourceMonitorModal onClose={() => setModal(null)} />
          </Suspense>
        )}
        {modal === "settings" && (
          <Suspense fallback={null}>
            <SettingsModal onClose={() => setModal(null)} />
          </Suspense>
        )}
        {closeConfirmOpen && (
          <Suspense fallback={null}>
            <CloseConfirmModal onClose={() => setCloseConfirmOpen(false)} />
          </Suspense>
        )}
        {glossaryModal && workbenchReady && (
          <Suspense fallback={null}>
            <GlossaryModal request={glossaryModal} onClose={() => glossary.closeModal()} />
          </Suspense>
        )}
        {updateOpen && (
          <Suspense fallback={null}>
            <UpdateModal initialSnapshot={getUpdaterSnapshot()} onClose={() => setUpdateOpen(false)} />
          </Suspense>
        )}
      </div>
    </CoreProvider>
  );
}
