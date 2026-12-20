import type { WorkspaceRecord, WorktreeInfo } from "@nexum/rpc-types";
import { useEffect, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import type { ContextMenuItem } from "../components/ContextMenu";
import { Icon } from "../components/icons";
import { useAction } from "../components/useAction";
import { samePath } from "../file-viewer/fileLinkParser";
import { InspectorError, InspectorSection, RowMenuButton, useRowMenu } from "./InspectorSection";
import { setSectionCollapsed } from "./rightPanePrefs";
import { SubagentsTasksSection } from "./SubagentsTasksSection";
import type { RightInspectorPaneProps, RightPaneActions, RightPaneTerminal } from "./types";

function lastSegment(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

/** ワークツリー一覧。アクティブセッションが使うワークツリー（`sessionWorktreePath`）を先頭に強調表示する。 */
function WorktreeSection({
  workspace,
  worktrees,
  sessionId,
  sessionWorktreePath,
  actions,
  peer,
}: {
  workspace: WorkspaceRecord;
  worktrees: WorktreeInfo[];
  sessionId: string;
  sessionWorktreePath?: string;
  actions: RightPaneActions;
  /** 接続先 PC のワークスペースなら `true`。ピア先で起動できないターミナル項目を出さない。 */
  peer: boolean;
}) {
  const { t } = useTranslation();
  const [formOpen, setFormOpen] = useState(false);
  const [branch, setBranch] = useState("");
  const [createBranch, setCreateBranch] = useState(true);
  const action = useAction();
  const menu = useRowMenu();
  const closeMenu = menu.close;
  // セッション切替時は旧セッションに紐づくコンテキストメニューを閉じる。
  useEffect(() => {
    closeMenu();
  }, [sessionId, closeMenu]);
  const workspaceId = workspace.workspace_id;
  const isCurrentWorktree = (path: string) => Boolean(sessionWorktreePath && samePath(path, sessionWorktreePath));
  const sorted = [...worktrees].sort((a, b) => Number(isCurrentWorktree(b.path)) - Number(isCurrentWorktree(a.path)));

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const trimmed = branch.trim();
    if (!trimmed) return;
    const ok = await action.run(() =>
      actions.createWorktree({ workspace_id: workspaceId, branch: trimmed, create_branch: createBranch }),
    );
    if (ok) {
      setBranch("");
      setFormOpen(false);
    }
  };

  const openDiff = (path: string) => actions.openPanel(workspaceId, { kind: "diff", workspaceId, worktreePath: path });

  const menuItems = (worktree: WorktreeInfo): ContextMenuItem[] => [
    { id: "diff", label: t("worktrees.openDiff"), icon: "code", onSelect: () => openDiff(worktree.path) },
    {
      id: "session",
      label: t("rightPane.worktreeNewSession", { defaultValue: "このワークツリーで新規セッション" }),
      icon: "chat",
      onSelect: () => actions.requestNewSession({ workspaceId, worktreePath: worktree.path }),
    },
    ...(peer
      ? []
      : [
          {
            id: "terminal",
            label: t("rightPane.worktreeNewTerminal", { defaultValue: "このワークツリーで新規ターミナル" }),
            icon: "terminal" as const,
            onSelect: () =>
              void action.run(async () => {
                const pty = await actions.createTerminal({
                  workspace_id: workspaceId,
                  session_id: sessionId,
                  cwd: worktree.path,
                  cols: 80,
                  rows: 24,
                });
                actions.openPanel(workspaceId, { kind: "pty", ptyId: pty.pty_id });
              }),
          },
        ]),
    {
      id: "copy",
      label: t("sidebar.copyPath"),
      icon: "copy",
      onSelect: () => void action.run(() => navigator.clipboard.writeText(worktree.path)),
    },
    { type: "separator" },
    {
      id: "remove",
      label: t("worktrees.remove", { name: lastSegment(worktree.path) }),
      icon: "trash",
      danger: true,
      disabled: worktree.is_main,
      onSelect: () => {
        if (worktree.is_main) return;
        if (window.confirm(t("worktrees.removeConfirm", { name: lastSegment(worktree.path) }))) {
          void action.run(() => actions.removeWorktree(workspaceId, worktree.path));
        }
      },
    },
  ];

  if (workspace.is_scratch) {
    return (
      <InspectorSection section="worktrees" title={t("worktrees.title")}>
        <p className="nx-ri-empty">{t("rightPane.noWorkspaceHint")}</p>
      </InspectorSection>
    );
  }

  if (!workspace.is_git_repo) {
    return (
      <InspectorSection section="worktrees" title={t("worktrees.title")}>
        <p className="nx-ri-empty">{t("worktrees.notGit")}</p>
      </InspectorSection>
    );
  }

  return (
    <InspectorSection
      section="worktrees"
      title={t("worktrees.title")}
      count={worktrees.length}
      action={
        <button
          type="button"
          className="nx-ri-icon-button"
          aria-label={t("worktrees.add")}
          title={t("worktrees.add")}
          aria-expanded={formOpen}
          onClick={() => {
            if (!formOpen) setSectionCollapsed("worktrees", false);
            setFormOpen(!formOpen);
          }}
        >
          <Icon name={formOpen ? "x" : "plus"} />
        </button>
      }
    >
      {formOpen && (
        <form className="nx-ri-form" onSubmit={submit}>
          <label>
            <span>{t("worktrees.branch")}</span>
            <input
              className="mono"
              required
              value={branch}
              placeholder={t("worktrees.branchPlaceholder")}
              onChange={(e) => setBranch(e.target.value)}
            />
          </label>
          <label className="nx-ri-checkbox">
            <input type="checkbox" checked={createBranch} onChange={(e) => setCreateBranch(e.target.checked)} />
            <span>{t("worktrees.createBranch")}</span>
          </label>
          <button type="submit" className="button primary" disabled={action.pending || !branch.trim()}>
            {t("common.create")}
          </button>
        </form>
      )}
      <InspectorError error={action.error} />
      {worktrees.length === 0 ? (
        <p className="nx-ri-empty">{t("worktrees.empty")}</p>
      ) : (
        <ul className="nx-ri-list">
          {sorted.map((worktree) => {
            const name = worktree.branch ?? t("worktrees.detached");
            const current = isCurrentWorktree(worktree.path);
            return (
              <li
                key={worktree.path}
                className="nx-ri-row"
                data-session-worktree={current ? "true" : undefined}
                aria-current={current ? "true" : undefined}
                onContextMenu={(e) => menu.openAt(e, menuItems(worktree))}
              >
                <span className="nx-ri-row-icon">
                  <Icon name="branch" />
                </span>
                <button
                  type="button"
                  className="nx-ri-row-main"
                  title={t("worktrees.openDiff")}
                  onClick={() => openDiff(worktree.path)}
                >
                  <span className="nx-ri-row-title mono">{name}</span>
                  <span className="nx-ri-row-sub mono">{worktree.path}</span>
                </button>
                {worktree.is_main && <span className="tag accent">{t("worktrees.main")}</span>}
                <RowMenuButton
                  label={t("rightPane.rowMenu", { name, defaultValue: "{{name}} の操作" })}
                  onOpen={(e) => menu.openAt(e, menuItems(worktree))}
                />
              </li>
            );
          })}
        </ul>
      )}
      {menu.element}
    </InspectorSection>
  );
}

/** アクティブセッションに紐づくターミナルだけを一覧し、新規作成も同じセッションへ紐づける。 */
function TerminalSection({
  workspaceId,
  sessionId,
  terminals,
  actions,
}: {
  workspaceId: string;
  sessionId: string;
  terminals: RightPaneTerminal[];
  actions: RightPaneActions;
}) {
  const { t } = useTranslation();
  const action = useAction();
  const menu = useRowMenu();
  const clearErrorRef = useRef(action.clearError);
  clearErrorRef.current = action.clearError;
  const closeMenu = menu.close;
  // セッション切替時は旧セッションの操作エラーとコンテキストメニューをリセットする。
  useEffect(() => {
    clearErrorRef.current();
    closeMenu();
  }, [sessionId, closeMenu]);
  const sorted = terminals
    .filter((terminal) => terminal.info.session_id === sessionId)
    .sort((a, b) => a.info.created_at_ms - b.info.created_at_ms);
  const open = (ptyId: string) => actions.openPanel(workspaceId, { kind: "pty", ptyId });

  const create = () =>
    void action.run(async () => {
      const pty = await actions.createTerminal({ workspace_id: workspaceId, session_id: sessionId, cols: 80, rows: 24 });
      open(pty.pty_id);
    });

  const menuItems = ({ info, exited }: RightPaneTerminal): ContextMenuItem[] => {
    const name = lastSegment(info.shell);
    return [
      { id: "open", label: t("rightPane.open", { defaultValue: "開く" }), icon: "terminal", onSelect: () => open(info.pty_id) },
      {
        id: "kill",
        label: t("terminals.kill", { name }),
        icon: "stop",
        disabled: exited,
        onSelect: () => void action.run(() => actions.killTerminal(info.pty_id)),
      },
      { type: "separator" },
      {
        id: "delete",
        label: t("rightPane.terminalDelete", { name, defaultValue: "{{name}} を削除" }),
        icon: "trash",
        danger: true,
        onSelect: () => {
          if (
            !exited &&
            !window.confirm(
              t("rightPane.terminalDeleteConfirm", {
                name,
                defaultValue: "実行中のターミナル「{{name}}」を停止して削除しますか？",
              }),
            )
          ) {
            return;
          }
          void action.run(() => actions.deleteTerminal(info.pty_id, !exited));
        },
      },
    ];
  };

  return (
    <InspectorSection
      section="terminals"
      title={t("terminals.title")}
      count={sorted.length}
      action={
        <button
          type="button"
          className="nx-ri-icon-button"
          aria-label={t("terminals.new")}
          title={t("terminals.new")}
          disabled={action.pending}
          onClick={create}
        >
          <Icon name="plus" />
        </button>
      }
    >
      <InspectorError error={action.error} />
      {sorted.length === 0 ? (
        <p className="nx-ri-empty">{t("terminals.empty")}</p>
      ) : (
        <ul className="nx-ri-list">
          {sorted.map((terminal) => {
            const { info, exited } = terminal;
            const name = lastSegment(info.shell);
            return (
              <li key={info.pty_id} className="nx-ri-row" onContextMenu={(e) => menu.openAt(e, menuItems(terminal))}>
                <button type="button" className="nx-ri-row-main" onClick={() => open(info.pty_id)}>
                  <span className="nx-ri-row-title">
                    <span className="tone-dot" data-tone={exited ? "stopped" : "running"} />
                    <span className="mono">{name}</span>
                  </span>
                  <span className="nx-ri-row-sub mono">
                    {info.cwd} · {t(exited ? "terminals.exited" : "terminals.alive")}
                  </span>
                </button>
                <RowMenuButton
                  label={t("rightPane.rowMenu", { name, defaultValue: "{{name}} の操作" })}
                  onOpen={(e) => menu.openAt(e, menuItems(terminal))}
                />
              </li>
            );
          })}
        </ul>
      )}
      {menu.element}
    </InspectorSection>
  );
}

/** 「このセッション」ゾーン: アクティブセッション単位のワークツリー・ターミナル・サブエージェント/タスクの 3 段の折りたたみセクション。 */
export function WorktreeTerminalTab({
  workspace,
  activeSessionId,
  activeTimeline,
  worktrees,
  terminals,
  sessions,
  workflowRuns,
  actions,
  peerName,
}: Pick<
  RightInspectorPaneProps,
  "workspace" | "activeTimeline" | "worktrees" | "terminals" | "sessions" | "workflowRuns" | "actions" | "peerName"
> & {
  activeSessionId: string;
}) {
  const { t } = useTranslation();
  if (!workspace) {
    return <p className="nx-ri-empty">{t("rightPane.noWorkspace", { defaultValue: "ワークスペースを選択してください。" })}</p>;
  }
  const activeSession = sessions.find((item) => item.session_id === activeSessionId);
  return (
    <>
      <WorktreeSection
        workspace={workspace}
        worktrees={worktrees}
        sessionId={activeSessionId}
        sessionWorktreePath={activeSession?.worktree_path}
        actions={actions}
        peer={Boolean(peerName)}
      />
      {peerName ? (
        <InspectorSection section="terminals" title={t("terminals.title")}>
          <p className="nx-ri-empty">{t("rightPane.peerTerminalHint", { name: peerName })}</p>
        </InspectorSection>
      ) : (
        <TerminalSection workspaceId={workspace.workspace_id} sessionId={activeSessionId} terminals={terminals} actions={actions} />
      )}
      <SubagentsTasksSection
        workspaceId={workspace.workspace_id}
        activeSessionId={activeSessionId}
        activeTimeline={activeTimeline}
        sessions={sessions}
        workflowRuns={workflowRuns}
        actions={actions}
      />
    </>
  );
}
