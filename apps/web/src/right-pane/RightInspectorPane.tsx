import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { activateView, closeView, useOpenViewsStore } from "../open-views/openViewsStore";
import { InspectorSection } from "./InspectorSection";
import type { RightInspectorPaneProps as BaseRightInspectorPaneProps } from "./types";
import { WorktreeTerminalTab } from "./WorktreeTerminalTab";
import "./right-inspector.css";

export type { NewSessionRequest, RightPaneActions, RightPaneTerminal } from "./types";

export interface RightInspectorPaneProps extends BaseRightInspectorPaneProps {
  /** 開いているビュー行のクリック時。省略時は `openViewsStore.activateView` で前面復帰する。 */
  onActivateOpenView?: (id: string) => void;
  /** 開いているビュー行の `×` 押下時。省略時は `openViewsStore.closeView`。 */
  onCloseOpenView?: (id: string) => void;
}

/** 開いている／最小化中のファイル・ブラウザービュー一覧。ビューが無い間は描画しない。 */
function OpenViewsSection({ onActivate, onClose }: { onActivate: (id: string) => void; onClose: (id: string) => void }) {
  const { t } = useTranslation();
  const { views, activeViewId, minimized } = useOpenViewsStore();
  if (views.length === 0) return null;
  return (
    <InspectorSection section="openViews" title={t("openViews.title")} count={views.length}>
      <ul className="nx-ri-list">
        {views.map((view) => {
          const status = minimized ? "minimized" : view.id === activeViewId ? "visible" : null;
          return (
            <li key={view.id} className="nx-ri-row" data-open-view-status={status ?? undefined}>
              <span className="nx-ri-row-icon">
                <Icon name={view.kind === "file" ? "file" : "globe"} />
              </span>
              <button type="button" className="nx-ri-row-main" title={view.subtitle} onClick={() => onActivate(view.id)}>
                <span className="nx-ri-row-title">{view.title}</span>
                <span className="nx-ri-row-sub mono">{view.subtitle}</span>
              </button>
              {status && (
                <span className="nx-ri-ov-status" data-status={status}>
                  {t(status === "minimized" ? "openViews.statusMinimized" : "openViews.statusVisible")}
                </span>
              )}
              <button
                type="button"
                className="nx-ri-icon-button"
                aria-label={`${t("openViews.closeView")}: ${view.title}`}
                title={t("openViews.closeView")}
                onClick={() => onClose(view.id)}
              >
                <Icon name="x" />
              </button>
            </li>
          );
        })}
      </ul>
    </InspectorSection>
  );
}

/**
 * 右ペイン本体。開いているビュー・Worktree・ターミナル・サブエージェント/タスクのセクションに専念する。
 * GitHub と使用量は独立モーダル（`GithubModal` / `UsageModal`）へ分離した。
 * `React.lazy` で遅延読み込みする前提で default export し、ルートの `data-right-inspector-root` は
 * バンドル検査で遅延チャンク所属を判定する署名。
 */
export default function RightInspectorPane({
  onActivateOpenView = activateView,
  onCloseOpenView = closeView,
  ...props
}: RightInspectorPaneProps) {
  const { t } = useTranslation();
  const title = t("rightPane.title", { defaultValue: "インスペクター" });

  return (
    <aside className="nx-ri-root" data-right-inspector-root="true" aria-label={title}>
      <header className="nx-ri-header">
        <h2 className="nx-ri-heading">{title}</h2>
        <button
          type="button"
          className="nx-ri-icon-button"
          aria-label={t("rightPane.toggleRightPane")}
          title={t("rightPane.toggleRightPane")}
          onClick={props.onClose}
        >
          <Icon name="x" />
        </button>
      </header>
      <div className="nx-ri-body">
        <OpenViewsSection onActivate={onActivateOpenView} onClose={onCloseOpenView} />
        <WorktreeTerminalTab key={props.workspace?.workspace_id} {...props} />
      </div>
    </aside>
  );
}
