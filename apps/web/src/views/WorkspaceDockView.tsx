import "dockview-react/dist/styles/dockview.css";
import "./workspace-dock.css";
import type { PtyInfo } from "@nexum/rpc-types";
import {
  DockviewReact,
  themeDark,
  type DockviewApi,
  type DockviewReadyEvent,
  type IDockviewPanelProps,
} from "dockview-react";
import { createContext, lazy, Suspense, useCallback, useContext, useEffect, useState, type ReactNode } from "react";
import type { TFunction } from "i18next";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useCore, type CoreState } from "../core-store";
import { getDockPanelExtension } from "../extensions";
import { AgentSessionPanel } from "../panels/AgentSessionPanel";
import { dockPanelId, type DockOpenRequest, type DockPanelRef } from "./dockTypes";

const PtyTerminalPanel = lazy(() => import("../panels/PtyTerminalPanel"));
const DiffViewerPanel = lazy(() => import("../panels/DiffViewerPanel"));
const LeaseMonitorPanel = lazy(() => import("../panels/LeaseMonitorPanel"));
const SftpExplorerPanel = lazy(() => import("../panels/SftpExplorerPanel"));
const DbInspectorPanel = lazy(() => import("../panels/DbInspectorPanel"));

const LAYOUT_SAVE_DEBOUNCE_MS = 400;

function shellName(shell: string): string {
  return shell.split(/[\\/]/).filter(Boolean).pop() ?? shell;
}

interface PanelSpec {
  id: string;
  component: DockPanelRef["kind"];
  params: Record<string, unknown>;
  title: string;
  renderer?: "always";
}

function panelOptions(ref: DockPanelRef, state: CoreState, t: TFunction): PanelSpec {
  const id = dockPanelId(ref);
  switch (ref.kind) {
    case "session":
      return {
        id,
        component: "session",
        params: { sessionId: ref.sessionId },
        title: state.sessions[ref.sessionId]?.title ?? ref.sessionId,
      };
    case "pty": {
      const pty = state.ptys[ref.ptyId];
      return {
        id,
        component: "pty",
        params: { ptyId: ref.ptyId },
        title: pty ? shellName(pty.info.shell) : ref.ptyId,
        // 非表示タブでも xterm の DOM と接続を保持する。
        renderer: "always",
      };
    }
    case "diff": {
      const worktree = state.worktreesByWorkspace[ref.workspaceId]?.find((w) => w.path === ref.worktreePath);
      const name = worktree?.branch ?? shellName(ref.worktreePath ?? state.workspaces[ref.workspaceId]?.root_path ?? "");
      return {
        id,
        component: "diff",
        params: { workspaceId: ref.workspaceId, ...(ref.worktreePath ? { worktreePath: ref.worktreePath } : {}) },
        title: t("diff.title", { name }),
      };
    }
    case "extension":
      return {
        id,
        component: "extension",
        params: { panelTypeId: ref.panelTypeId, instanceId: ref.instanceId, params: ref.params ?? {} },
        title: getDockPanelExtension(ref.panelTypeId)?.title ?? ref.panelTypeId,
      };
    case "lease-monitor":
      return { id, component: ref.kind, params: { targetId: ref.targetId }, title: t("leases.title") };
    case "sftp":
      return { id, component: ref.kind, params: { targetId: ref.targetId, leaseId: ref.leaseId }, title: t("sftp.title") };
    case "db-inspector":
      return { id, component: ref.kind, params: { profileId: ref.profileId }, title: t("dbInspector.title") };
  }
}

function SessionPanelHost({ params, api }: IDockviewPanelProps<{ sessionId: string }>) {
  const setTitle = useCallback((title: string) => api.setTitle(title), [api]);
  return <AgentSessionPanel sessionId={params.sessionId} onTitle={setTitle} />;
}

function PtyPanelHost({ params, api, containerApi }: IDockviewPanelProps<{ ptyId: string }>) {
  const { t } = useTranslation();
  const { store } = useCore();
  const restart = (pty: PtyInfo) => {
    containerApi.addPanel({
      ...panelOptions({ kind: "pty", ptyId: pty.pty_id }, store.getState(), t),
      position: { referencePanel: api.id, direction: "within" },
    });
    api.close();
  };
  return (
    <Suspense fallback={<div className="panel-placeholder">{t("pty.loading")}</div>}>
      <PtyTerminalPanel ptyId={params.ptyId} onRestarted={restart} onClose={() => api.close()} />
    </Suspense>
  );
}

function DiffPanelHost({ params }: IDockviewPanelProps<{ workspaceId: string; worktreePath?: string }>) {
  const { t } = useTranslation();
  return (
    <Suspense fallback={<div className="panel-placeholder">{t("diff.loading")}</div>}>
      <DiffViewerPanel workspaceId={params.workspaceId} worktreePath={params.worktreePath} />
    </Suspense>
  );
}

function ExtensionPanelHost({
  params,
}: IDockviewPanelProps<{ panelTypeId: string; instanceId: string; params: Record<string, string> }>) {
  const { t } = useTranslation();
  const workspaceId = useContext(DockWorkspaceContext);
  const extension = getDockPanelExtension(params.panelTypeId);
  if (!extension) {
    return <div className="panel-placeholder">{t("dock.extensionMissing", { id: params.panelTypeId })}</div>;
  }
  const Component = extension.component;
  return <Component workspaceId={workspaceId} instanceId={params.instanceId} params={params.params} />;
}

function RemotePanelSuspense({ children }: { children: ReactNode }) {
  const { t } = useTranslation();
  return <Suspense fallback={<div className="panel-placeholder">{t("remotes.loading")}</div>}>{children}</Suspense>;
}

function LeaseMonitorPanelHost({ params }: IDockviewPanelProps<{ targetId?: string }>) {
  const workspaceId = useContext(DockWorkspaceContext);
  return (
    <RemotePanelSuspense>
      <LeaseMonitorPanel workspaceId={workspaceId} targetId={params.targetId} />
    </RemotePanelSuspense>
  );
}

function SftpPanelHost({ params }: IDockviewPanelProps<{ targetId?: string; leaseId?: string }>) {
  const workspaceId = useContext(DockWorkspaceContext);
  return (
    <RemotePanelSuspense>
      <SftpExplorerPanel workspaceId={workspaceId} targetId={params.targetId} leaseId={params.leaseId} />
    </RemotePanelSuspense>
  );
}

function DbInspectorPanelHost({ params }: IDockviewPanelProps<{ profileId?: string }>) {
  const workspaceId = useContext(DockWorkspaceContext);
  const openInbox = useContext(DockInboxContext);
  return (
    <RemotePanelSuspense>
      <DbInspectorPanel workspaceId={workspaceId} profileId={params.profileId} onOpenInbox={openInbox} />
    </RemotePanelSuspense>
  );
}

function Watermark() {
  const { t } = useTranslation();
  return (
    <div className="dock-watermark">
      <h2>{t("dock.emptyTitle")}</h2>
      <p className="muted">{t("dock.emptyBody")}</p>
    </div>
  );
}

const DockWorkspaceContext = createContext("");
const DockInboxContext = createContext<(attentionId: string) => void>(() => {});

const components = {
  session: SessionPanelHost,
  pty: PtyPanelHost,
  diff: DiffPanelHost,
  extension: ExtensionPanelHost,
  "lease-monitor": LeaseMonitorPanelHost,
  sftp: SftpPanelHost,
  "db-inspector": DbInspectorPanelHost,
};

/**
 * ワークスペース単位の画面分割 Dock。
 *
 * マウント時に `workspace.dock_layout_json` から復元し、レイアウト変更をデバウンスして
 * `workspace.update_layout` へ保存する。復元に失敗した場合は空のレイアウトで開く。
 */
export default function WorkspaceDockView({
  workspaceId,
  openRequest,
  onOpenHandled,
  onOpenInbox,
}: {
  workspaceId: string;
  openRequest: DockOpenRequest | null;
  onOpenHandled: (nonce: number) => void;
  onOpenInbox: (attentionId: string) => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [api, setApi] = useState<DockviewApi | null>(null);
  const [restoreFailed, setRestoreFailed] = useState(false);

  const onReady = ({ api: readyApi }: DockviewReadyEvent) => {
    const layout = store.getState().workspaces[workspaceId]?.dock_layout_json;
    if (layout) {
      try {
        readyApi.fromJSON(JSON.parse(layout));
      } catch {
        readyApi.clear();
        setRestoreFailed(true);
      }
    }
    setApi(readyApi);
  };

  useEffect(() => {
    if (!api) return;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const save = () => {
      timer = null;
      if (!store.getState().workspaces[workspaceId]) return;
      let layout: string;
      try {
        layout = JSON.stringify(api.toJSON());
      } catch {
        return;
      }
      void store.saveLayout(workspaceId, layout).catch(() => {});
    };
    const subscription = api.onDidLayoutChange(() => {
      if (timer) clearTimeout(timer);
      timer = setTimeout(save, LAYOUT_SAVE_DEBOUNCE_MS);
    });
    return () => {
      subscription.dispose();
      if (timer) {
        clearTimeout(timer);
        save();
      }
    };
  }, [api, store, workspaceId]);

  useEffect(() => {
    if (!api || !openRequest || openRequest.workspaceId !== workspaceId) return;
    const existing = api.getPanel(dockPanelId(openRequest.ref));
    if (existing) existing.api.setActive();
    else api.addPanel(panelOptions(openRequest.ref, store.getState(), t));
    onOpenHandled(openRequest.nonce);
  }, [api, openRequest, onOpenHandled, store, t]);

  return (
    <div className="nx-dock">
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
      <DockWorkspaceContext.Provider value={workspaceId}>
        <DockInboxContext.Provider value={onOpenInbox}>
          <DockviewReact
            className="nx-dock-view"
            theme={themeDark}
            components={components}
            watermarkComponent={Watermark}
            onReady={onReady}
          />
        </DockInboxContext.Provider>
      </DockWorkspaceContext.Provider>
    </div>
  );
}
