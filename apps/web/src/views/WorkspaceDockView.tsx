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
import { lazy, Suspense, useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useCore, type CoreState } from "../core-store";
import { AgentSessionPanel } from "../panels/AgentSessionPanel";
import { dockPanelId, type DockOpenRequest, type DockPanelRef } from "./dockTypes";

const PtyTerminalPanel = lazy(() => import("../panels/PtyTerminalPanel"));

const LAYOUT_SAVE_DEBOUNCE_MS = 400;

function shellName(shell: string): string {
  return shell.split(/[\\/]/).filter(Boolean).pop() ?? shell;
}

interface PanelSpec {
  id: string;
  component: "session" | "pty";
  params: Record<string, string>;
  title: string;
  renderer?: "always";
}

function panelOptions(ref: DockPanelRef, state: CoreState): PanelSpec {
  if (ref.kind === "session") {
    return {
      id: dockPanelId(ref),
      component: "session",
      params: { sessionId: ref.sessionId },
      title: state.sessions[ref.sessionId]?.title ?? ref.sessionId,
    };
  }
  const pty = state.ptys[ref.ptyId];
  return {
    id: dockPanelId(ref),
    component: "pty",
    params: { ptyId: ref.ptyId },
    title: pty ? shellName(pty.info.shell) : ref.ptyId,
    // 非表示タブでも xterm の DOM と接続を保持する。
    renderer: "always",
  };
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
      ...panelOptions({ kind: "pty", ptyId: pty.pty_id }, store.getState()),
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

function Watermark() {
  const { t } = useTranslation();
  return (
    <div className="dock-watermark">
      <h2>{t("dock.emptyTitle")}</h2>
      <p className="muted">{t("dock.emptyBody")}</p>
    </div>
  );
}

const components = { session: SessionPanelHost, pty: PtyPanelHost };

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
}: {
  workspaceId: string;
  openRequest: DockOpenRequest | null;
  onOpenHandled: (nonce: number) => void;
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
    else api.addPanel(panelOptions(openRequest.ref, store.getState()));
    onOpenHandled(openRequest.nonce);
  }, [api, openRequest, onOpenHandled, store]);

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
      <DockviewReact
        className="nx-dock-view"
        theme={themeDark}
        components={components}
        watermarkComponent={Watermark}
        onReady={onReady}
      />
    </div>
  );
}
