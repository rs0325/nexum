import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { GithubInspectorTab } from "./GithubInspectorTab";
import { setRightPaneTab, useRightPanePrefs, type RightPaneTab } from "./rightPanePrefs";
import type { RightInspectorPaneProps } from "./types";
import { UsageQuotaTab } from "./UsageQuotaTab";
import { WorktreeTerminalTab } from "./WorktreeTerminalTab";
import "./right-inspector.css";

export type { NewSessionRequest, RightInspectorPaneProps, RightPaneActions, RightPaneTerminal } from "./types";

const TABS: { value: RightPaneTab; key: string; fallback: string }[] = [
  { value: "workspace", key: "rightPane.worktreeTerminalTab", fallback: "Worktree / Terminal" },
  { value: "github", key: "rightPane.githubTab", fallback: "GitHub" },
  { value: "usage", key: "rightPane.usageTab", fallback: "使用量" },
];

/**
 * 右ペイン本体。`React.lazy` で遅延読み込みする前提で default export する。
 * ルートの `data-right-inspector-root` はバンドル検査で遅延チャンク所属を判定する署名。
 */
export default function RightInspectorPane(props: RightInspectorPaneProps) {
  const { t } = useTranslation();
  const { tab } = useRightPanePrefs();
  const { workspace, activeSessionId, rpc, actions, onClose } = props;

  return (
    <aside
      className="nx-ri-root"
      data-right-inspector-root="true"
      aria-label={t("rightPane.title", { defaultValue: "インスペクター" })}
    >
      <header className="nx-ri-header">
        <div className="nx-ri-tabs" role="tablist">
          {TABS.map((item) => (
            <button
              key={item.value}
              type="button"
              role="tab"
              id={`nx-ri-tab-${item.value}`}
              aria-selected={tab === item.value}
              aria-controls="nx-ri-tabpanel"
              className="nx-ri-tab"
              onClick={() => setRightPaneTab(item.value)}
            >
              {t(item.key, { defaultValue: item.fallback })}
            </button>
          ))}
        </div>
        <button
          type="button"
          className="nx-ri-icon-button"
          aria-label={t("rightPane.toggleRightPane")}
          title={t("rightPane.toggleRightPane")}
          onClick={onClose}
        >
          <Icon name="x" />
        </button>
      </header>
      <div className="nx-ri-body" role="tabpanel" id="nx-ri-tabpanel" aria-labelledby={`nx-ri-tab-${tab}`}>
        {tab === "workspace" && <WorktreeTerminalTab key={workspace?.workspace_id} {...props} />}
        {tab === "github" && <GithubInspectorTab key={workspace?.workspace_id} workspace={workspace} rpc={rpc} actions={actions} />}
        {tab === "usage" && <UsageQuotaTab workspace={workspace} activeSessionId={activeSessionId} rpc={rpc} />}
      </div>
    </aside>
  );
}
