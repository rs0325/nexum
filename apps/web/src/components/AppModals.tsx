import type { WorkspaceRecord } from "@nexum/rpc-types";
import { lazy, Suspense, useMemo, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { AppModal } from "../App";
import type { ComposerInputMode } from "../composer/promptSettingsStore";
import type { RpcCaller } from "../daemon-client";
import type { GlossaryModalRequest } from "../glossary/glossaryStore";
import { openBrowserView } from "../open-views/openViewsStore";
import type { NewSessionRequest } from "../right-pane/types";
import type { Theme } from "../theme";
import { ErrorBoundary } from "./ErrorBoundary";

const RemoteSettingsModal = lazy(() => import("../views/RemoteSettingsModal"));
const SessionImportModal = lazy(() => import("../views/SessionImportModal"));
const AboutNoticesModal = lazy(() => import("./AboutNoticesModal"));
const GlossaryModal = lazy(() => import("../glossary/GlossaryModal"));
const SettingsModal = lazy(() => import("../settings/SettingsModal"));
const KeybindingsSettingsPanel = lazy(() => import("../keybindings/KeybindingsSettingsPanel"));
const HarnessSettingsModal = lazy(() => import("../modals/HarnessSettingsModal"));
const UsageModal = lazy(() => import("../modals/UsageModal"));
const GithubModal = lazy(() => import("../modals/GithubModal"));
const RemoteToolsModal = lazy(() => import("../modals/RemoteToolsModal"));

/** 設定モーダルの辞書タブを要求なしで開いたときの表示要求。再レンダーで辞書画面を作り直さないよう参照を固定する。 */
const DEFAULT_GLOSSARY_TAB: GlossaryModalRequest = { tab: "settings" };
const noop = () => {};

/** 設定モーダルの埋め込みタブ。背景・見出し・枠は設定モーダルのスコープ CSS で打ち消す。 */
function EmbeddedTab({ children }: { children: ReactNode }) {
  return (
    <div className="nx-settings-embedded-host">
      <Suspense fallback={null}>{children}</Suspense>
    </div>
  );
}

export interface AppModalsProps {
  modal: Exclude<AppModal, { kind: "resources" }>;
  activeWorkspaceId: string | null;
  activeWorkspace: WorkspaceRecord | null;
  workspaceList: WorkspaceRecord[];
  localSessionId: string | null;
  rpc: RpcCaller;
  theme: Theme;
  onThemeChange: (theme: Theme) => void;
  composerInputMode: ComposerInputMode;
  onComposerInputModeChange: (mode: ComposerInputMode) => void;
  onClose: () => void;
  onOpenImported: (workspaceId: string, sessionId: string) => void;
  onOpenUpdater: () => void;
  onRequestNewSession: (request: NewSessionRequest) => void;
  onOpenInbox: (attentionId: string) => void;
}

/** ワークベンチ上から開く設定・ハーネス・使用量・GitHub・リモートツールの遅延ロードモーダル群。 */
export default function AppModals({
  modal,
  activeWorkspaceId,
  activeWorkspace,
  workspaceList,
  localSessionId,
  rpc,
  theme,
  onThemeChange,
  composerInputMode,
  onComposerInputModeChange,
  onClose,
  onOpenImported,
  onOpenUpdater,
  onRequestNewSession,
  onOpenInbox,
}: AppModalsProps) {
  const { t } = useTranslation();
  const settingsModal = modal.kind === "settings" ? modal : null;
  const glossaryTab = useMemo<GlossaryModalRequest>(() => {
    const request = settingsModal?.glossaryRequest;
    if (settingsModal?.glossary) return settingsModal.glossary;
    return request ? { tab: "custom", term: request.term, contextExcerpt: request.contextExcerpt } : DEFAULT_GLOSSARY_TAB;
  }, [settingsModal]);

  switch (modal.kind) {
    case "settings": {
      const glossaryRequest = modal.glossaryRequest;
      const settingsKey = `${modal.tab ?? ""}:${glossaryTab.tab}:${glossaryTab.term ?? ""}`;
      return (
        <ErrorBoundary scope="panel" resetKey={settingsKey} dialogLabel={t("settings.title")} onClosePanel={onClose}>
          <SettingsModal
            key={settingsKey}
            onClose={onClose}
            initialTab={modal.tab}
            initialGlossaryRequest={glossaryRequest}
            theme={theme}
            onThemeChange={onThemeChange}
            composerInputMode={composerInputMode}
            onComposerInputModeChange={onComposerInputModeChange}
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
                <SessionImportModal onClose={noop} onOpenSession={onOpenImported} />
              </EmbeddedTab>
            )}
            renderAboutTab={() => (
              <EmbeddedTab>
                <AboutNoticesModal
                  onClose={noop}
                  onOpenUpdater={() => {
                    onClose();
                    onOpenUpdater();
                  }}
                />
              </EmbeddedTab>
            )}
            onOpenImportedSession={onOpenImported}
            onOpenUpdater={onOpenUpdater}
          />
        </ErrorBoundary>
      );
    }
    case "harness":
      return <HarnessSettingsModal workspaceId={activeWorkspaceId} onClose={onClose} />;
    case "usage":
      return (
        <UsageModal
          workspace={activeWorkspace}
          activeSessionId={localSessionId}
          rpc={rpc}
          onClose={onClose}
        />
      );
    case "github":
      return (
        <GithubModal
          workspaces={workspaceList}
          initialWorkspaceId={activeWorkspaceId}
          rpc={rpc}
          onRequestNewSession={onRequestNewSession}
          onOpenUrl={(url) => {
            onClose();
            openBrowserView({ kind: "url", url });
          }}
          onClose={onClose}
        />
      );
    case "remoteTools":
      return activeWorkspaceId ? (
        <RemoteToolsModal
          workspaceId={activeWorkspaceId}
          initialTab={modal.tab}
          onClose={onClose}
          onOpenInbox={(attentionId) => {
            onClose();
            onOpenInbox(attentionId);
          }}
        />
      ) : null;
  }
}
