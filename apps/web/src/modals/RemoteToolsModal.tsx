import { lazy, Suspense, useEffect, useState, type KeyboardEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon, type IconName } from "../components/icons";
import "./remote-tools-modal.css";

const LeaseMonitorPanel = lazy(() => import("../panels/LeaseMonitorPanel"));
const SftpExplorerPanel = lazy(() => import("../panels/SftpExplorerPanel"));
const DbInspectorPanel = lazy(() => import("../panels/DbInspectorPanel"));

export type RemoteToolTab = "leases" | "sftp" | "db";

const TABS: { id: RemoteToolTab; icon: IconName; labelKey: string }[] = [
  { id: "leases", icon: "server", labelKey: "remoteToolsModal.tabLease" },
  { id: "sftp", icon: "folder", labelKey: "remoteToolsModal.tabSftp" },
  { id: "db", icon: "database", labelKey: "remoteToolsModal.tabDb" },
];

export interface RemoteToolsModalProps {
  workspaceId: string;
  /** 開いた時点で選択するタブ。 */
  initialTab?: RemoteToolTab;
  onClose: () => void;
  /** DB インスペクタの書込み承認を Inbox で開く。 */
  onOpenInbox: (attentionId: string) => void;
}

/** リース監視・SFTP・DB インスペクタを左の縦タブで切り替えて 1 つのペインに表示するモーダル。 */
export function RemoteToolsModal({ workspaceId, initialTab = "leases", onClose, onOpenInbox }: RemoteToolsModalProps) {
  const { t } = useTranslation();
  const [tab, setTab] = useState<RemoteToolTab>(initialTab);

  useEffect(() => setTab(initialTab), [initialTab]);

  useEffect(() => {
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape" && !event.isComposing) onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  /** 縦タブは上下矢印・Home・End で移動する。 */
  const onTabKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    const index = TABS.findIndex((x) => x.id === tab);
    const next =
      event.key === "ArrowDown"
        ? TABS[(index + 1) % TABS.length]
        : event.key === "ArrowUp"
          ? TABS[(index + TABS.length - 1) % TABS.length]
          : event.key === "Home"
            ? TABS[0]
            : event.key === "End"
              ? TABS[TABS.length - 1]
              : null;
    if (!next) return;
    event.preventDefault();
    setTab(next.id);
    event.currentTarget.parentElement?.querySelector<HTMLButtonElement>(`[data-tab="${next.id}"]`)?.focus();
  };

  return (
    <div className="nx-rtm-backdrop" onMouseDown={onClose}>
      <section
        className="nx-rtm"
        role="dialog"
        aria-modal="true"
        aria-label={t("remoteToolsModal.title")}
        data-remote-tools-modal-root="true"
        onMouseDown={(e) => e.stopPropagation()}
      >
        <header className="nx-rtm-header">
          <h2>{t("remoteToolsModal.title")}</h2>
          <button type="button" className="icon-button ghost" aria-label={t("common.close")} onClick={onClose}>
            <Icon name="x" />
          </button>
        </header>
        <div className="nx-rtm-body">
          <nav className="nx-rtm-nav" role="tablist" aria-orientation="vertical" aria-label={t("remoteToolsModal.navLabel")}>
            {TABS.map((entry) => (
              <button
                key={entry.id}
                type="button"
                role="tab"
                id={`nx-rtm-tab-${entry.id}`}
                data-tab={entry.id}
                aria-selected={tab === entry.id}
                aria-controls="nx-rtm-pane"
                tabIndex={tab === entry.id ? 0 : -1}
                onClick={() => setTab(entry.id)}
                onKeyDown={onTabKeyDown}
              >
                <Icon name={entry.icon} />
                <span>{t(entry.labelKey)}</span>
              </button>
            ))}
          </nav>
          <div className="nx-rtm-pane" id="nx-rtm-pane" role="tabpanel" aria-labelledby={`nx-rtm-tab-${tab}`}>
            <Suspense fallback={<div className="panel-placeholder">{t("remotes.loading")}</div>}>
              {tab === "leases" && <LeaseMonitorPanel workspaceId={workspaceId} />}
              {tab === "sftp" && <SftpExplorerPanel workspaceId={workspaceId} />}
              {tab === "db" && <DbInspectorPanel workspaceId={workspaceId} onOpenInbox={onOpenInbox} />}
            </Suspense>
          </div>
        </div>
      </section>
    </div>
  );
}

export default RemoteToolsModal;
