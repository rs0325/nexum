import "./workspace-dock.css";
import type { PtyInfo } from "@nexum/rpc-types";
import {
  lazy,
  startTransition,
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
import { ErrorBoundary } from "../components/ErrorBoundary";
import { Icon } from "../components/icons";
import {
  isPeerScopedId,
  parsePeerScopedId,
  selectAnySession,
  selectAnyWorkspace,
  useCore,
  useCoreState,
  type CoreState,
} from "../core-store";
import { getDockPanelExtension } from "../extensions";
import {
  AgentSessionPanel,
  PaneActionButtons,
  WorkspaceMissingBanner,
  type SessionRecoveryShellActions,
} from "../panels/AgentSessionPanel";
import {
  dockPanelDescriptor,
  type DockOpenMode,
  type DockOpenRequest,
  type DockPanelDescriptor,
  type DockPanelRef,
  type PaneActions,
} from "./dockTypes";
import {
  closePane,
  computeSplitGeometry,
  countLeaves,
  focusPane,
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
      return selectAnySession(state, ref.sessionId)?.title ?? ref.sessionId;
    case "pty": {
      const pty = state.ptys[ref.ptyId];
      return pty ? shellName(pty.info.shell) : ref.ptyId;
    }
    case "diff": {
      const worktree = state.worktreesByWorkspace[ref.workspaceId]?.find((w) => w.path === ref.worktreePath);
      const name = worktree?.branch ?? shellName(ref.worktreePath ?? selectAnyWorkspace(state, ref.workspaceId)?.root_path ?? "");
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
  onRebindWorkspace?: (workspaceId: string) => void;
}

/** セッション以外のパネル本体。 */
function PanelBody({ panel, workspaceId, onOpenInbox, onReplace, onRebindWorkspace }: PanelBodyProps) {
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
          <DiffViewerPanel workspaceId={ref.workspaceId} worktreePath={ref.worktreePath} onRebindWorkspace={onRebindWorkspace} />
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

/** セッション以外のパネルへ付ける、タイトルと閉鎖操作だけの薄いヘッダ。 */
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

/** パネル未割当のペイン。案内は出さず、複数ペイン時だけ閉じるボタンを置く。 */
function EmptyCleanPane({ actions }: { actions: PaneActions }) {
  const { t } = useTranslation();
  return (
    <div className="nx-split-empty-clean" data-testid="dock-empty-clean">
      {actions.canClose && (
        <button
          type="button"
          className="icon-button ghost nx-split-empty-close"
          aria-label={t("splitPane.closePane")}
          title={t("splitPane.closePane")}
          data-pane-close-button=""
          onClick={actions.onClosePane}
        >
          <Icon name="x" />
        </button>
      )}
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
  /** @deprecated 空ペインの案内撤去により使用しない。呼び出し側の互換のためだけに受け付ける。 */
  onRequestNewSession?: (workspaceId: string) => void;
  /** セッションパネルのファイル・URL 参照、辞書登録、失敗回復の委譲先。 */
  sessionShellActions?: SessionRecoveryShellActions;
  /** アクティブペインのセッションと、全ペインで開いているセッション一覧が変わるたびに通知する。 */
  onLayoutSessionsChange?: (snapshot: DockLayoutSessions) => void;
  ref?: Ref<WorkspaceDockHandle>;
}

/** Dock のペイン配置から求めたセッション表示状態。 */
export interface DockLayoutSessions {
  activeSessionId: string | null;
  openSessionIds: string[];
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
  sessionShellActions,
  onLayoutSessionsChange,
  ref,
}: WorkspaceDockProps) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [restored] = useState(() => parseWorkspaceLayout(store.getState().workspaces[workspaceId]?.dock_layout_json));
  const [layout, setLayout] = useState<WorkspaceSplitLayoutV2>(restored.layout);
  const [restoreFailed, setRestoreFailed] = useState(restored.issue === "invalid");
  // ピアのワークスペースは自端末の一覧に無いため、消失表示の対象外になる。
  const missingWorkspace = useCoreState((s) => {
    const workspace = s.workspaces[workspaceId];
    return workspace && !workspace.is_scratch && workspace.root_missing === true ? workspace : undefined;
  });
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

  const openPanel = useCallback((panelRef: DockPanelRef, mode?: DockOpenMode) => {
    const open = () => setLayout((current) => openPanelInLayout(current, dockPanelDescriptor(panelRef), mode));
    if (panelRef.kind === "session") startTransition(open);
    else open();
  }, []);

  // ピアのセッション・差分は別 PC のワークスペースに属するため、表示中のワークスペースの Dock へそのまま開く。
  useEffect(() => {
    if (!openRequest) return;
    const peerSession = openRequest.ref.kind === "session" && isPeerScopedId(openRequest.ref.sessionId);
    if (openRequest.workspaceId !== workspaceId && !peerSession && !isPeerScopedId(openRequest.workspaceId)) return;
    openPanel(openRequest.ref, openRequest.mode);
    onOpenHandled(openRequest.nonce);
  }, [openRequest, onOpenHandled, workspaceId, openPanel]);

  useImperativeHandle(
    ref,
    () => ({
      openPanel,
      splitActivePane: (direction, panelRef) =>
        setLayout((current) =>
          splitPane(current, current.activePaneId, direction, panelRef ? dockPanelDescriptor(panelRef) : null),
        ),
      closeActivePane: () => setLayout((current) => closePane(current, current.activePaneId)),
    }),
    [openPanel],
  );

  const { panes, sashes } = useMemo(() => computeSplitGeometry(layout.root), [layout.root]);

  // ハイドレーション後もローカル・ピアのどちらにも無いピアセッションのペインは取り除く。
  // PC グループの状態を取得できていない間は判断できないため残す。
  // 接続中のピアはスナップショット同期前のため、セッションが未着でも閉じない。
  const missingPeerPaneIds = useCoreState((state) => {
    if (!state.hydrated || !state.peerGroup) return "";
    const { group, members } = state.peerGroup;
    const missing = panes.filter((pane) => {
      if (pane.panel?.ref.kind !== "session") return false;
      const peerId = parsePeerScopedId(pane.panel.ref.sessionId)?.peerId;
      if (!peerId || selectAnySession(state, pane.panel.ref.sessionId)) return false;
      return !group || members.find((m) => m.peer_id === peerId)?.status !== "connecting";
    });
    return missing.length > 0 ? JSON.stringify(missing.map((pane) => pane.paneId)) : "";
  });
  useEffect(() => {
    if (!missingPeerPaneIds) return;
    setLayout((current) =>
      (JSON.parse(missingPeerPaneIds) as string[])
        .reduce(
          (next, paneId) => (countLeaves(next.root) > 1 ? closePane(next, paneId) : setPanePanel(next, paneId, null)),
          current,
        ),
    );
  }, [missingPeerPaneIds]);
  const paneCount = countLeaves(layout.root);
  const multi = paneCount > 1;
  const resize = useCallback((branchId: string, ratio: number) => setLayout((current) => resizeBranch(current, branchId, ratio)), []);

  const paneIdsKey = panes.map((p) => p.paneId).join("\0");
  const paneActionsById = useMemo(() => {
    const map = new Map<string, PaneActions>();
    if (!paneIdsKey) return map;
    for (const paneId of paneIdsKey.split("\0")) {
      map.set(paneId, {
        canClose: multi,
        onClosePane: () => setLayout((current) => closePane(current, paneId)),
      });
    }
    return map;
  }, [paneIdsKey, multi]);

  const sessionOf = (panel: DockPanelDescriptor | null) => (panel?.ref.kind === "session" ? panel.ref.sessionId : null);
  const activeSessionId = sessionOf(panes.find((pane) => pane.paneId === layout.activePaneId)?.panel ?? null);
  const openSessionIds = useMemo(
    () => [...new Set(panes.map((pane) => sessionOf(pane.panel)).filter((id): id is string => id !== null))],
    [panes],
  );
  const notifySessions = useRef(onLayoutSessionsChange);
  notifySessions.current = onLayoutSessionsChange;
  const notifiedSessions = useRef<DockLayoutSessions | null>(null);
  useEffect(() => {
    const prev = notifiedSessions.current;
    if (
      prev &&
      prev.activeSessionId === activeSessionId &&
      prev.openSessionIds.length === openSessionIds.length &&
      prev.openSessionIds.every((id, i) => id === openSessionIds[i])
    ) {
      return;
    }
    const next = { activeSessionId, openSessionIds };
    notifiedSessions.current = next;
    notifySessions.current?.(next);
  }, [activeSessionId, openSessionIds]);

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
      {missingWorkspace && (
        <WorkspaceMissingBanner workspace={missingWorkspace} onRebind={sessionShellActions?.openRebindWorkspace} />
      )}
      <div ref={rootRef} className="nx-split-root" data-multi={multi}>
        {panes.map((pane) => {
          const actions = paneActionsById.get(pane.paneId) ?? {
            canClose: multi,
            onClosePane: () => setLayout((current) => closePane(current, pane.paneId)),
          };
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
                <EmptyCleanPane actions={actions} />
              ) : (
                <ErrorBoundary scope="panel" resetKey={pane.panel.id} onClosePanel={() => replace(null)}>
                  {pane.panel.ref.kind === "session" ? (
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
                        <PanelBody
                          panel={pane.panel}
                          workspaceId={workspaceId}
                          onOpenInbox={onOpenInbox}
                          onReplace={replace}
                          onRebindWorkspace={sessionShellActions?.openRebindWorkspace}
                        />
                      </div>
                    </div>
                  )}
                </ErrorBoundary>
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
