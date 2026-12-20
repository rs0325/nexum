import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { classifyFileKind } from "../file-viewer/fileKind";
import type { OpenViewEntry } from "./openViewsStore";
import "./open-views.css";

export interface OpenViewsSidebarProps {
  views: OpenViewEntry[];
  activeViewId: string | null;
  onActivate: (id: string) => void;
  onClose: (id: string) => void;
  /** 指定時のみ下部に「新規ブラウザー」ボタンを表示する。 */
  onNewBrowser?: () => void;
  /** 指定時のみ下部に「すべて閉じる」ボタンを表示する。 */
  onCloseAll?: () => void;
}

/** ファイルビューアと統合ブラウザーのモーダル左側に置く、開いているビューの一覧・横断切替サイドバー。 */
export function OpenViewsSidebar({ views, activeViewId, onActivate, onClose, onNewBrowser, onCloseAll }: OpenViewsSidebarProps) {
  const { t } = useTranslation();
  const [collapsed, setCollapsed] = useState(false);
  const title = t("openViews.title");

  return (
    <nav
      className="nx-ov-sidebar"
      aria-label={title}
      data-open-views-sidebar="true"
      data-collapsed={collapsed ? "true" : "false"}
    >
      <header className="nx-ov-header">
        {!collapsed && (
          <>
            <span className="nx-ov-title">{title}</span>
            <span className="nx-ov-count">{views.length}</span>
          </>
        )}
        <button
          type="button"
          className="nx-ov-icon-btn"
          aria-expanded={!collapsed}
          aria-label={t("openViews.toggleSidebar")}
          title={t("openViews.toggleSidebar")}
          onClick={() => setCollapsed((prev) => !prev)}
        >
          <Icon name="sidebar" />
        </button>
      </header>
      {!collapsed && (
        <>
          <ul className="nx-ov-list">
            {views.length === 0 ? (
              <li className="nx-ov-empty">{t("openViews.empty")}</li>
            ) : (
              views.map((view) => {
                const active = view.id === activeViewId;
                return (
                  <li key={view.id} className="nx-ov-row" data-kind={view.kind} data-active={active ? "true" : undefined}>
                    <button
                      type="button"
                      className="nx-ov-item"
                      aria-current={active ? "true" : undefined}
                      title={view.subtitle}
                      onClick={() => onActivate(view.id)}
                    >
                      <Icon name={view.kind === "file" ? "file" : "globe"} />
                      <span
                        className="nx-ov-name"
                        data-file-kind={view.kind === "file" ? classifyFileKind(view.title) : undefined}
                      >
                        {view.title}
                      </span>
                    </button>
                    <button
                      type="button"
                      className="nx-ov-icon-btn nx-ov-close"
                      aria-label={`${t("openViews.closeView")}: ${view.title}`}
                      title={t("openViews.closeView")}
                      onClick={() => onClose(view.id)}
                    >
                      <Icon name="x" />
                    </button>
                  </li>
                );
              })
            )}
          </ul>
          {(onNewBrowser || onCloseAll) && (
            <footer className="nx-ov-footer">
              {onNewBrowser && (
                <button type="button" className="nx-ov-text-btn" onClick={onNewBrowser}>
                  <Icon name="plus" />
                  <span>{t("openViews.newBrowser")}</span>
                </button>
              )}
              {onCloseAll && (
                <button type="button" className="nx-ov-text-btn" disabled={views.length === 0} onClick={onCloseAll}>
                  <Icon name="x" />
                  <span>{t("openViews.closeAll")}</span>
                </button>
              )}
            </footer>
          )}
        </>
      )}
    </nav>
  );
}
