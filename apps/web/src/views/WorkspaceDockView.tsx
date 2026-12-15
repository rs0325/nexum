import "./workspace-dock.css";
import type { PtyInfo } from "@nexum/rpc-types";
import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type PointerEvent,
  type ReactNode,
  type Ref,
  type RefObject,
} from "react";
import type { TFunction } from "i18next";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useCore, useCoreState, type CoreState } from "../core-store";
import { getDockPanelExtension } from "../extensions";
import { AgentSessionPanel, PaneActionButtons } from "../panels/AgentSessionPanel";
import {
  dockPanelDescriptor,
  type DockOpenMode,
  type DockOpenRequest,
  type DockPanelDescriptor,
  type DockPanelRef,
  type PaneActions,
  type SessionShellActions,
} from "./dockTypes";
import {
  closePane,
  computeSplitGeometry,
  countLeaves,
  focusPane,
  MAX_SPLIT_PANES,
  openPanelInLayout,
  parseWorkspaceLayout,
  resizeBranch,
  serializeWorkspaceLayout,
  setPanePanel,
  splitPane,
  type SashRect,
  type SplitDirection,
  type WorkspaceSplitLayoutV2,
} from "./splitTree";

const PtyTerminalPanel = lazy(() => import("../panels/PtyTerminalPanel"));
const DiffViewerPanel = lazy(() => import("../panels/DiffViewerPanel"));
const LeaseMonitorPanel = lazy(() => import("../panels/LeaseMonitorPanel"));
const SftpExplorerPanel = lazy(() => import("../panels/SftpExplorerPanel"));
const DbInspectorPanel = lazy(() => import("../panels/DbInspectorPanel"));

const LAYOUT_SAVE_DEBOUNCE_MS = 400;
const SASH_KEY_STEP = 0.05;
const noop = () => {};

/** 親から Dock を操作するハンドル。 */
export interface WorkspaceDockHandle {
  openPanel: (ref: DockPanelRef, mode?: DockOpenMode) => void;
  splitActivePane: (direction: SplitDirection, ref?: DockPanelRef) => void;
  closeActivePane: () => void;
}

function shellName(shell: string): string {
  return shell.split(/[\\/]/).filter(Boolean).pop() ?? shell;
}

function panelTitle(ref: DockPanelRef, state: CoreState, t: TFunction): string {
  switch (ref.kind) {
    case "session":
      return state.sessions[ref.sessionId]?.title ?? ref.sessionId;
    case "pty": {
      const pty = state.ptys[ref.ptyId];
      return pty ? shellName(pty.info.shell) : ref.ptyId;
    }
    case "diff": {
      const worktree = state.worktreesByWorkspace[ref.workspaceId]?.find((w) => w.path === ref.worktreePath);
      const name = worktree?.branch ?? shellName(ref.worktreePath ?? state.workspaces[ref.workspaceId]?.root_path ?? "");
      return t("diff.title", { name });
    }
    case "extension":
      return getDockPanelExtension(ref.panelTypeId)?.title ?? ref.panelTypeId;
    case "lease-monitor":
      return t("leases.title");
    case "sftp":
      return t("sftp.title");
    case "db-inspector":
      return t("dbInspector.title");
  }
}

function RemotePanelSuspense({ children }: { children: ReactNode }) {
  const { t } = useTranslation();
  return <Suspense fallback={<div className="panel-placeholder">{t("remotes.loading")}</div>}>{children}</Suspense>;
}

function ExtensionPanelHost({ workspaceId, panelRef }: { workspaceId: string; panelRef: Extract<DockPanelRef, { kind: "extension" }> }) {
  const { t } = useTranslation();
  const extension = getDockPanelExtension(panelRef.panelTypeId);
  if (!extension) {
    return <div className="panel-placeholder">{t("dock.extensionMissing", { id: panelRef.panelTypeId })}</div>;
  }
  const Component = extension.component;
  return <Component workspaceId={workspaceId} instanceId={panelRef.instanceId} params={panelRef.params ?? {}} />;
}

interface PanelBodyProps {
  panel: DockPanelDescriptor;
  workspaceId: string;
  onOpenInbox: (attentionId: string) => void;
  onReplace: (panel: DockPanelDescriptor | null) => void;
}

/** セッション以外のパネル本体。 */
function PanelBody({ panel, workspaceId, onOpenInbox, onReplace }: PanelBodyProps) {
  const { t } = useTranslation();
  const ref = panel.ref;
  switch (ref.kind) {
    case "session":
      return null;
    case "pty":
      return (
        <Suspense fallback={<div className="panel-placeholder">{t("pty.loading")}</div>}>
          <PtyTerminalPanel
            ptyId={ref.ptyId}
            onRestarted={(pty: PtyInfo) => onReplace(dockPanelDescriptor({ kind: "pty", ptyId: pty.pty_id }))}
            onClose={() => onReplace(null)}
          />
        </Suspense>
      );
    case "diff":
      return (
        <Suspense fallback={<div className="panel-placeholder">{t("diff.loading")}</div>}>
          <DiffViewerPanel workspaceId={ref.workspaceId} worktreePath={ref.worktreePath} />
        </Suspense>
      );
    case "extension":
      return <ExtensionPanelHost workspaceId={workspaceId} panelRef={ref} />;
    case "lease-monitor":
      return (
        <RemotePanelSuspense>
          <LeaseMonitorPanel workspaceId={workspaceId} targetId={ref.targetId} />
        </RemotePanelSuspense>
      );
    case "sftp":
      return (
        <RemotePanelSuspense>
          <SftpExplorerPanel workspaceId={workspaceId} targetId={ref.targetId} leaseId={ref.leaseId} />
        </RemotePanelSuspense>
      );
    case "db-inspector":
      return (
        <RemotePanelSuspense>
          <DbInspectorPanel workspaceId={workspaceId} profileId={ref.profileId} onOpenInbox={onOpenInbox} />
        </RemotePanelSuspense>
      );
  }
}

/** セッション以外のパネルへ付ける、タイトルと分割操作だけの薄いヘッダ。 */
function PaneHeader({ panel, actions }: { panel: DockPanelDescriptor; actions: PaneActions }) {
  const { t } = useTranslation();
  const title = useCoreState((state) => panelTitle(panel.ref, state, t));
  return (
    <header className="nx-pane-header">
      <span className="nx-pane-title">{title}</span>
      <PaneActionButtons actions={actions} />
    </header>
  );
}

/** 空ペイン。同じワークスペースのセッションから表示対象を選ぶ。 */
function EmptyPane({
  workspaceId,
  actions,
  onPick,
  onRequestNewSession,
}: {
  workspaceId: string;
  actions: PaneActions;
  onPick: (sessionId: string) => void;
  onRequestNewSession?: (workspaceId: string) => void;
}) {
  const { t } = useTranslation();
  const sessions = useCoreState((state) => state.sessions);
  const candidates = useMemo(
    () =>
      Object.values(sessions)
        .filter((session) => session.workspace_id === workspaceId)
        .sort((a, b) => b.updated_at_ms - a.updated_at_ms),
    [sessions, workspaceId],
  );
  return (
    <div className="nx-pane-empty">
      <div className="nx-pane-empty-card">
        <h2>{t("splitPane.emptyTitle")}</h2>
        <p className="muted">{t("splitPane.emptyBody")}</p>
        {candidates.length > 0 && (
          <ul className="nx-pane-session-list">
            {candidates.map((session) => (
              <li key={session.session_id}>
                <button type="button" className="nx-pane-session" onClick={() => onPick(session.session_id)}>
                  <span className="tone-dot" data-tone={session.status === "running" ? "running" : "idle"} />
                  <span className="nx-pane-session-title">{session.title}</span>
                </button>
              </li>
            ))}
          </ul>
        )}
        <div className="nx-pane-empty-actions">
          {onRequestNewSession && (
            <button type="button" className="button primary" onClick={() => onRequestNewSession(workspaceId)}>
              <Icon name="plus" />
              {t("splitPane.newSession")}
            </button>
          )}
          {actions.canClose && (
            <button type="button" className="button" data-pane-close-button="" onClick={actions.onClosePane}>
              <Icon name="x" />
              {t("splitPane.closePane")}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

function Sash({
  sash,
  rootRef,
  onResize,
}: {
  sash: SashRect;
  rootRef: RefObject<HTMLDivElement | null>;
  onResize: (branchId: string, ratio: number) => void;
}) {
  const { t } = useTranslation();
  const horizontal = sash.direction === "horizontal";
  const dragging = useRef(false);
  const style = horizontal
    ? { left: `${sash.positionPct}%`, top: `${sash.regionTopPct}%`, height: `${sash.regionHeightPct}%` }
    : { top: `${sash.positionPct}%`, left: `${sash.regionLeftPct}%`, width: `${sash.regionWidthPct}%` };

  const onPointerMove = (event: PointerEvent<HTMLDivElement>) => {
    const root = rootRef.current;
    if (!dragging.current || !root) return;
    // キャプチャを失ったままボタンが離された場合の張り付きを解消する。
    if (event.pointerType === "mouse" && event.buttons === 0) {
      dragging.current = false;
      return;
    }
    const rect = root.getBoundingClientRect();
    const containerSize = horizontal ? rect.width : rect.height;
    const size = horizontal ? sash.regionWidthPct : sash.regionHeightPct;
    if (containerSize <= 0 || size <= 0) return;
    const pct = ((horizontal ? event.clientX - rect.left : event.clientY - rect.top) / containerSize) * 100;
    const start = horizontal ? sash.regionLeftPct : sash.regionTopPct;
    onResize(sash.branchId, (pct - start) / size);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const keys = horizontal ? ["ArrowLeft", "ArrowRight"] : ["ArrowUp", "ArrowDown"];
    const index = keys.indexOf(event.key);
    if (index < 0) return;
    event.preventDefault();
    onResize(sash.branchId, sash.ratio + (index === 0 ? -SASH_KEY_STEP : SASH_KEY_STEP));
  };

  return (
    <div
      className="nx-split-sash"
      data-direction={sash.direction}
      style={style}
      role="separator"
      tabIndex={0}
      aria-label={t("splitPane.resizeHandle")}
      aria-orientation={horizontal ? "vertical" : "horizontal"}
      aria-valuemin={15}
      aria-valuemax={85}
      aria-valuenow={Math.round(sash.ratio * 100)}
      onPointerDown={(event) => {
        if (event.button !== 0) return;
        event.preventDefault();
        dragging.current = true;
        try {
          event.currentTarget.setPointerCapture?.(event.pointerId);
        } catch {
          // キャプチャできなくてもドラッグ自体は継続できる。
        }
      }}
      onPointerMove={onPointerMove}
      onPointerUp={() => (dragging.current = false)}
      onPointerCancel={() => (dragging.current = false)}
      onLostPointerCapture={() => (dragging.current = false)}
      onKeyDown={onKeyDown}
    />
  );
}

/** 閉じるボタン上の操作では、閉じる対象ペインをアクティブ化しない（アクティブペインを維持する）。 */
function isPaneCloseTarget(target: EventTarget): boolean {
  return target instanceof Element && target.closest("[data-pane-close-button]") !== null;
}

interface WorkspaceDockProps {
  workspaceId: string;
  openRequest: DockOpenRequest | null;
  onOpenHandled: (nonce: number) => void;
  onOpenInbox: (attentionId: string) => void;
  /** 空ペインの「新規セッション」。未指定ならボタンを出さない。 */
  onRequestNewSession?: (workspaceId: string) => void;
  /** セッションパネルのファイル・URL 参照と辞書登録の委譲先。 */
  sessionShellActions?: SessionShellActions;
  ref?: Ref<WorkspaceDockHandle>;
}

/**
 * ワークスペース単位の分割ペイン Dock（最大 4 ペイン・上部タブなし）。
 *
 * マウント時に `workspace.dock_layout_json` から復元し（旧 Dockview 形式は移行）、レイアウト変更を
 * デバウンスして `workspace.update_layout` へ保存する。復元できない場合は空のレイアウトで開く。
 * ペインはツリーをフラットな絶対配置へ投影して描画するため、分割・閉鎖で既存ペインは再マウントされない。
 * `workspaceId` が変わると本体を作り直し、保留中の保存は旧ワークスペースへ確定させる。
 */
export default function WorkspaceDockView(props: WorkspaceDockProps) {
  return <WorkspaceDockInner key={props.workspaceId} {...props} />;
}

function WorkspaceDockInner({
  workspaceId,
  openRequest,
  onOpenHandled,
  onOpenInbox,
  onRequestNewSession,
  sessionShellActions,
  ref,
}: WorkspaceDockProps) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [restored] = useState(() => parseWorkspaceLayout(store.getState().workspaces[workspaceId]?.dock_layout_json));
  const [layout, setLayout] = useState<WorkspaceSplitLayoutV2>(restored.layout);
  const [restoreFailed, setRestoreFailed] = useState(restored.issue === "invalid");
  const rootRef = useRef<HTMLDivElement>(null);

  // 移行・修復したレイアウトは初回から保存し直す。
  const savedLayout = useRef<WorkspaceSplitLayoutV2 | null>(
    restored.issue === "migrated" || restored.issue === "repaired" ? null : restored.layout,
  );
  const latestLayout = useRef(layout);
  latestLayout.current = layout;
  const saveTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const save = useCallback(() => {
    saveTimer.current = null;
    if (!store.getState().workspaces[workspaceId]) return;
    savedLayout.current = latestLayout.current;
    void store.saveLayout(workspaceId, serializeWorkspaceLayout(latestLayout.current)).catch(() => {});
  }, [store, workspaceId]);

  useEffect(() => {
    if (layout === savedLayout.current) return;
    if (saveTimer.current) clearTimeout(saveTimer.current);
    saveTimer.current = setTimeout(save, LAYOUT_SAVE_DEBOUNCE_MS);
  }, [layout, save]);

  useEffect(
    () => () => {
      if (!saveTimer.current) return;
      clearTimeout(saveTimer.current);
      save();
    },
    [save],
  );

  useEffect(() => {
    if (!openRequest || openRequest.workspaceId !== workspaceId) return;
    setLayout((current) => openPanelInLayout(current, dockPanelDescriptor(openRequest.ref), openRequest.mode));
    onOpenHandled(openRequest.nonce);
  }, [openRequest, onOpenHandled, workspaceId]);

  useImperativeHandle(
    ref,
    () => ({
      openPanel: (panelRef, mode) => setLayout((current) => openPanelInLayout(current, dockPanelDescriptor(panelRef), mode)),
      splitActivePane: (direction, panelRef) =>
        setLayout((current) =>
          splitPane(current, current.activePaneId, direction, panelRef ? dockPanelDescriptor(panelRef) : null),
        ),
      closeActivePane: () => setLayout((current) => closePane(current, current.activePaneId)),
    }),
    [],
  );

  const { panes, sashes } = useMemo(() => computeSplitGeometry(layout.root), [layout.root]);
  const paneCount = countLeaves(layout.root);
  const multi = paneCount > 1;
  const resize = useCallback((branchId: string, ratio: number) => setLayout((current) => resizeBranch(current, branchId, ratio)), []);

  const actionsFor = (paneId: string): PaneActions => ({
    canSplit: paneCount < MAX_SPLIT_PANES,
    canClose: multi,
    onSplitRight: () => setLayout((current) => splitPane(current, paneId, "horizontal")),
    onSplitDown: () => setLayout((current) => splitPane(current, paneId, "vertical")),
    onClosePane: () => setLayout((current) => closePane(current, paneId)),
  });

  return (
    <div className="nx-dock" data-workspace-split-root="true">
      {restoreFailed && (
        <div className="dock-banner" role="alert">
          <span>{t("dock.layoutRestoreFailed")}</span>
          <button
            type="button"
            className="icon-button ghost"
            aria-label={t("common.close")}
            onClick={() => setRestoreFailed(false)}
          >
            <Icon name="x" />
          </button>
        </div>
      )}
      <div ref={rootRef} className="nx-split-root" data-multi={multi}>
        {panes.map((pane) => {
          const actions = actionsFor(pane.paneId);
          const replace = (panel: DockPanelDescriptor | null) =>
            setLayout((current) =>
              !panel && countLeaves(current.root) > 1 ? closePane(current, pane.paneId) : setPanePanel(current, pane.paneId, panel),
            );
          const focus = () => setLayout((current) => focusPane(current, pane.paneId));
          return (
            <div
              key={pane.paneId}
              className="nx-split-pane"
              data-pane-id={pane.paneId}
              data-active={pane.paneId === layout.activePaneId}
              style={{
                left: `${pane.leftPct}%`,
                top: `${pane.topPct}%`,
                width: `${pane.widthPct}%`,
                height: `${pane.heightPct}%`,
              }}
              onPointerDownCapture={(event) => !isPaneCloseTarget(event.target) && focus()}
              onFocusCapture={(event) => !isPaneCloseTarget(event.target) && focus()}
            >
              {!pane.panel ? (
                <EmptyPane
                  workspaceId={workspaceId}
                  actions={actions}
                  onPick={(sessionId) => replace(dockPanelDescriptor({ kind: "session", sessionId }))}
                  onRequestNewSession={onRequestNewSession}
                />
              ) : pane.panel.ref.kind === "session" ? (
                <AgentSessionPanel
                  key={pane.panel.id}
                  sessionId={pane.panel.ref.sessionId}
                  onTitle={noop}
                  paneActions={actions}
                  shellActions={sessionShellActions}
                />
              ) : (
                <div key={pane.panel.id} className="nx-pane-frame" data-panel-id={pane.panel.id}>
                  <PaneHeader panel={pane.panel} actions={actions} />
                  <div className="nx-pane-body">
                    <PanelBody panel={pane.panel} workspaceId={workspaceId} onOpenInbox={onOpenInbox} onReplace={replace} />
                  </div>
                </div>
              )}
            </div>
          );
        })}
        {sashes.map((sash) => (
          <Sash key={sash.branchId} sash={sash} rootRef={rootRef} onResize={resize} />
        ))}
      </div>
    </div>
  );
}
