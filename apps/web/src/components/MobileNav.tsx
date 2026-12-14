import { useState } from "react";
import { useTranslation } from "react-i18next";
import type { AppModal } from "../App";
import { selectPendingAttentionCount, useCore, useCoreState } from "../core-store";
import { shouldShowUpdatePill, updatePillLabel, useUpdater } from "../desktop-updater";
import { useGlossaryStore } from "../glossary/glossaryStore";
import { toggleRightPane } from "../right-pane/rightPanePrefs";
import { Icon } from "./icons";

/**
 * 768px 未満で表示する下部ナビゲーション。Triage Inbox（未解決件数バッジ付き）・会話ストリーム（Dock）・
 * ワークスペース切替ドロワー・右インスペクター・統合設定・遠隔設定・会話の引継ぎ・リソースモニター・略語辞書のメニューを切り替える。
 * 表示幅の判定は CSS が行う。
 * デスクトップ版で更新あり・適用中のときは「その他」へ通知ドットを付け、メニュー先頭にアップデート項目を出す。
 */
export function MobileNav({
  drawerOpen,
  onToggleDrawer,
  onModal,
  onOpenUpdater,
}: {
  drawerOpen: boolean;
  onToggleDrawer: () => void;
  onModal: (modal: AppModal) => void;
  onOpenUpdater: () => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const glossary = useGlossaryStore();
  const activeView = useCoreState((s) => s.activeView);
  const pendingCount = useCoreState(selectPendingAttentionCount);
  const [menuOpen, setMenuOpen] = useState(false);
  const updater = useUpdater();
  const showUpdate = updater !== null && shouldShowUpdatePill(updater);
  const choose = (modal: AppModal) => {
    setMenuOpen(false);
    onModal(modal);
  };
  return (
    <nav className="mobile-nav" aria-label={t("mobileNav.label")}>
      {menuOpen && (
        <div className="mobile-nav-menu">
          {showUpdate && (
            <button
              type="button"
              className="mobile-nav-update"
              onClick={() => {
                setMenuOpen(false);
                onOpenUpdater();
              }}
            >
              <Icon name="update" />
              {updatePillLabel(t, updater)}
            </button>
          )}
          <button
            type="button"
            onClick={() => {
              setMenuOpen(false);
              toggleRightPane();
            }}
          >
            <Icon name="sidebarRight" />
            {t("mobileNav.inspector")}
          </button>
          <button type="button" onClick={() => choose("settings")}>
            <Icon name="settings" />
            {t("settings.openSettings")}
          </button>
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
        {showUpdate && <span className="update-dot" aria-hidden="true" />}
      </button>
    </nav>
  );
}
