import type {
  GithubAvailabilityStatus,
  GithubIssueStateFilter,
  GithubLabelChip,
  GithubSummaryResult,
  WorkspaceRecord,
} from "@nexum/rpc-types";
import { useCallback, useEffect, useRef, useState, type MouseEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { formatUserErrorMessage } from "../errors/formatUserError";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import { InspectorSection } from "./InspectorSection";
import type { RightPaneActions } from "./types";

const STATE_FILTERS: { value: GithubIssueStateFilter; key: string }[] = [
  { value: "open", key: "rightPane.githubFilterOpen" },
  { value: "closed", key: "rightPane.githubFilterClosed" },
  { value: "all", key: "rightPane.githubFilterAll" },
];

const GUIDANCE_KEYS: Record<Exclude<GithubAvailabilityStatus, "ready">, string> = {
  not_git_repo: "rightPane.githubNotGit",
  no_github_remote: "rightPane.githubNoRemote",
  gh_cli_missing: "rightPane.githubGhMissing",
  gh_unauthenticated: "rightPane.githubGhUnauth",
  command_failed: "rightPane.githubError",
};

/**
 * 外部ブラウザで開いてよい URL を正規化して返す。
 * 制御文字・前後空白を含むもの、`https:` 以外（`javascript:` / `data:` 等）、認証情報付きのものは `null`。
 */
export function safeExternalUrl(url: string | undefined): string | null {
  if (!url || url !== url.trim() || /[\u0000-\u001f\u007f]/.test(url)) return null;
  try {
    const parsed = new URL(url);
    return parsed.protocol === "https:" && !parsed.username && !parsed.password ? parsed.href : null;
  } catch {
    return null;
  }
}

function labelStyle(label: GithubLabelChip) {
  return label.color && /^[0-9a-f]{6}$/i.test(label.color) ? { borderColor: `#${label.color}`, color: `#${label.color}` } : undefined;
}

/**
 * 選択中ワークスペースの GitHub マイルストーン進捗と Issue 一覧（読み取り専用）。`GithubModal` の本体。
 * `onOpenUrl` を渡すと Issue リンクの修飾キーなし左クリックを委譲し、未指定時は新規タブで外部リンクとして開く。
 */
export function GithubInspectorTab({
  workspace,
  rpc,
  actions,
  onOpenUrl,
}: {
  workspace: WorkspaceRecord | null;
  rpc: RpcCaller;
  actions: Pick<RightPaneActions, "requestNewSession">;
  onOpenUrl?: (url: string) => void;
}) {
  const { t } = useTranslation();
  const [stateFilter, setStateFilter] = useState<GithubIssueStateFilter>("open");
  const [label, setLabel] = useState("");
  const [milestone, setMilestone] = useState("");
  const [summary, setSummary] = useState<GithubSummaryResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const requestId = useRef(0);
  const workspaceId = workspace?.workspace_id;

  const load = useCallback(
    async (forceRefresh: boolean) => {
      if (!workspaceId) return;
      const id = ++requestId.current;
      setLoading(true);
      setError(null);
      try {
        const result = await rpc("github.summary", {
          workspace_id: workspaceId,
          state_filter: stateFilter,
          ...(label ? { label } : {}),
          ...(milestone ? { milestone } : {}),
          force_refresh: forceRefresh,
        });
        if (id === requestId.current) setSummary(result);
      } catch (err) {
        if (id === requestId.current) setError(formatUserErrorMessage(err));
      } finally {
        if (id === requestId.current) setLoading(false);
      }
    },
    [rpc, workspaceId, stateFilter, label, milestone],
  );

  useEffect(() => {
    void load(false);
    return () => {
      requestId.current += 1;
    };
  }, [load]);

  if (!workspaceId) {
    return <p className="nx-ri-empty">{t("rightPane.noWorkspace", { defaultValue: "ワークスペースを選択してください。" })}</p>;
  }

  const refreshButton = (
    <button
      type="button"
      className="nx-ri-icon-button"
      aria-label={t("rightPane.refresh", { defaultValue: "再読み込み" })}
      title={t("rightPane.refresh", { defaultValue: "再読み込み" })}
      disabled={loading}
      onClick={() => void load(true)}
    >
      <Icon name="refresh" />
    </button>
  );

  if (error || (summary && summary.status !== "ready")) {
    const fallbackKey = summary && summary.status !== "ready"
      ? GUIDANCE_KEYS[summary.status as Exclude<GithubAvailabilityStatus, "ready">]
      : undefined;
    const message = error
      ? t("rightPane.githubError")
      : summary?.guidance_message
        ? formatUserErrorMessage(summary.guidance_message, fallbackKey)
        : t(fallbackKey!);
    return (
      <div className="nx-ri-guidance" role="status" data-status={error ? "rpc_error" : summary?.status}>
        <Icon name="github" />
        <p>{message}</p>
        {error && <p className="nx-ri-row-sub">{error}</p>}
        <button type="button" className="button" disabled={loading} onClick={() => void load(true)}>
          {t("rightPane.refresh", { defaultValue: "再読み込み" })}
        </button>
      </div>
    );
  }

  const issues = summary?.issues ?? [];
  const handleLinkClick = (event: MouseEvent<HTMLAnchorElement>, href: string) => {
    if (!onOpenUrl || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    onOpenUrl(href);
  };
  const milestones = summary?.milestones ?? [];

  return (
    <>
      <div className="nx-ri-toolbar">
        <div className="nx-ri-pills" role="group" aria-label={t("rightPane.githubStateFilter", { defaultValue: "状態" })}>
          {STATE_FILTERS.map((filter) => (
            <button
              key={filter.value}
              type="button"
              className="nx-ri-pill-button"
              aria-pressed={stateFilter === filter.value}
              onClick={() => setStateFilter(filter.value)}
            >
              {t(filter.key)}
            </button>
          ))}
        </div>
        {refreshButton}
      </div>
      <div className="nx-ri-toolbar">
        <select
          aria-label={t("rightPane.githubAllLabels")}
          value={label}
          onChange={(e) => setLabel(e.target.value)}
        >
          <option value="">{t("rightPane.githubAllLabels")}</option>
          {(summary?.available_labels ?? []).map((name) => (
            <option key={name} value={name}>
              {name}
            </option>
          ))}
        </select>
        <select
          aria-label={t("rightPane.githubAllMilestones")}
          value={milestone}
          onChange={(e) => setMilestone(e.target.value)}
        >
          <option value="">{t("rightPane.githubAllMilestones")}</option>
          {milestones.map((item) => (
            <option key={item.number} value={item.title}>
              {item.title}
            </option>
          ))}
        </select>
      </div>
      {summary?.repo_slug && <p className="nx-ri-row-sub mono">{summary.repo_slug}</p>}
      <InspectorSection section="milestones" title={t("rightPane.githubMilestones")} count={milestones.length}>
        {milestones.length === 0 ? (
          <p className="nx-ri-empty">{t("rightPane.githubNoMilestones", { defaultValue: "マイルストーンはありません。" })}</p>
        ) : (
          <ul className="nx-ri-list">
            {milestones.map((item) => {
              const total = item.open_issues + item.closed_issues;
              const percent = total === 0 ? 0 : Math.round((item.closed_issues / total) * 100);
              return (
                <li key={item.number} className="nx-ri-card" data-milestone={item.number}>
                  <div className="nx-ri-card-head">
                    <span className="nx-ri-row-title">{item.title}</span>
                    <span className="nx-ri-row-sub mono">
                      {item.closed_issues} / {total} · {percent}%
                    </span>
                  </div>
                  <div
                    className="nx-ri-progress"
                    role="progressbar"
                    aria-label={item.title}
                    aria-valuemin={0}
                    aria-valuemax={100}
                    aria-valuenow={percent}
                  >
                    <span style={{ width: `${percent}%` }} />
                  </div>
                  {item.due_on && <span className="nx-ri-row-sub">{item.due_on.slice(0, 10)}</span>}
                </li>
              );
            })}
          </ul>
        )}
      </InspectorSection>
      <InspectorSection section="issues" title={t("rightPane.githubIssues")} count={issues.length}>
        {issues.length === 0 ? (
          <p className="nx-ri-empty">{t("rightPane.githubEmpty")}</p>
        ) : (
          <ul className="nx-ri-list">
            {issues.map((issue) => {
              const href = safeExternalUrl(issue.url);
              return (
                <li key={issue.number} className="nx-ri-row" data-issue={issue.number}>
                  <span className="nx-ri-issue-state" data-state={issue.state.toLowerCase()} />
                  <div className="nx-ri-row-main">
                    {href ? (
                      <a
                        className="nx-ri-row-title"
                        href={href}
                        target="_blank"
                        rel="noopener noreferrer"
                        onClick={(event) => handleLinkClick(event, href)}
                      >
                        <span className="mono">#{issue.number}</span> {issue.title}
                      </a>
                    ) : (
                      <span className="nx-ri-row-title">
                        <span className="mono">#{issue.number}</span> {issue.title}
                      </span>
                    )}
                    <span className="nx-ri-chips">
                      {issue.labels.map((chip) => (
                        <span key={chip.name} className="nx-ri-chip" style={labelStyle(chip)}>
                          {chip.name}
                        </span>
                      ))}
                      {issue.milestone_title && <span className="nx-ri-row-sub">{issue.milestone_title}</span>}
                    </span>
                  </div>
                  <button
                    type="button"
                    className="nx-ri-icon-button nx-ri-reveal"
                    aria-label={t("rightPane.githubCreateSession")}
                    title={t("rightPane.githubCreateSession")}
                    onClick={() =>
                      actions.requestNewSession({ workspaceId, title: `#${issue.number} ${issue.title}` })
                    }
                  >
                    <Icon name="chat" />
                  </button>
                </li>
              );
            })}
          </ul>
        )}
      </InspectorSection>
    </>
  );
}
