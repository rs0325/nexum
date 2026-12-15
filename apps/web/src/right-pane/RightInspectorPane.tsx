import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import type { RightInspectorPaneProps } from "./types";
import { WorktreeTerminalTab } from "./WorktreeTerminalTab";
import "./right-inspector.css";

export type { NewSessionRequest, RightInspectorPaneProps, RightPaneActions, RightPaneTerminal } from "./types";

/**
 * 右ペイン本体。Worktree・ターミナル・サブエージェント/タスクの 3 セクションに専念する。
 * GitHub と使用量は独立モーダル（`GithubModal` / `UsageModal`）へ分離した。
 * `React.lazy` で遅延読み込みする前提で default export し、ルートの `data-right-inspector-root` は
 * バンドル検査で遅延チャンク所属を判定する署名。
 */
export default function RightInspectorPane(props: RightInspectorPaneProps) {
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
        <WorktreeTerminalTab key={props.workspace?.workspace_id} {...props} />
      </div>
    </aside>
  );
}
