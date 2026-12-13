import { useState } from "react";
import { useTranslation } from "react-i18next";
import type { AppModal } from "../App";
import { selectPendingAttentionCount, useCore, useCoreState } from "../core-store";
import { useGlossaryStore } from "../glossary/glossaryStore";
import { Icon } from "./icons";

/**
 * 768px 未満で表示する下部ナビゲーション。Triage Inbox（未解決件数バッジ付き）・会話ストリーム（Dock）・
 * ワークスペース切替ドロワー・遠隔設定・セッション移植・リソースモニター・略語辞書のメニューを切り替える。表示幅の判定は CSS が行う。
 */
export function MobileNav({
  drawerOpen,
  onToggleDrawer,
  onModal,
}: {
  drawerOpen: boolean;
  onToggleDrawer: () => void;
  onModal: (modal: AppModal) => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const glossary = useGlossaryStore();
  const activeView = useCoreState((s) => s.activeView);
  const pendingCount = useCoreState(selectPendingAttentionCount);
  const [menuOpen, setMenuOpen] = useState(false);
  const choose = (modal: AppModal) => {
    setMenuOpen(false);
    onModal(modal);
  };
  return (
    <nav className="mobile-nav" aria-label={t("mobileNav.label")}>
      {menuOpen && (
        <div className="mobile-nav-menu">
          <button type="button" onClick={() => choose("remote")}>
            <Icon name="remote" />
            {t("remoteSettings.open")}
          </button>
          <button type="button" onClick={() => choose("import")}>
            <Icon name="import" />
            {t("sessionImport.open")}
          </button>
          <button type="button" onClick={() => choose("resources")}>
            <Icon name="activity" />
            {t("resourceMonitor.open")}
          </button>
          <button
            type="button"
            onClick={() => {
              setMenuOpen(false);
              glossary.openModal("settings");
            }}
          >
            <Icon name="book" />
            {t("glossary.mobileMenu")}
          </button>
        </div>
      )}
      <button type="button" aria-pressed={activeView === "inbox"} onClick={() => store.setActiveView("inbox")}>
        <Icon name="inbox" />
        <span>{t("mobileNav.inbox")}</span>
        {pendingCount > 0 && (
          <span className="count-badge" aria-label={t("views.pendingCount", { count: pendingCount })}>
            {pendingCount}
          </span>
        )}
      </button>
      <button type="button" aria-pressed={activeView === "dock"} onClick={() => store.setActiveView("dock")}>
        <Icon name="chat" />
        <span>{t("mobileNav.stream")}</span>
      </button>
      <button type="button" aria-pressed={drawerOpen} onClick={onToggleDrawer}>
        <Icon name="folder" />
        <span>{t("mobileNav.workspaces")}</span>
      </button>
      <button type="button" aria-expanded={menuOpen} onClick={() => setMenuOpen(!menuOpen)}>
        <Icon name="menu" />
        <span>{t("mobileNav.more")}</span>
      </button>
    </nav>
  );
}
