import type { SessionSummary, WorkflowRunDetail } from "@nexum/rpc-types";
import { useEffect, useRef, useState, type MouseEvent } from "react";
import { useTranslation } from "react-i18next";
import type { ContextMenuItem } from "../components/ContextMenu";
import { ModelIcon } from "../components/ModelIcon";
import { useAction } from "../components/useAction";
import { formatSessionModelEffort } from "../model-meta/modelMeta";
import { InspectorError, InspectorSection, RowMenuButton, useRowMenu } from "./InspectorSection";
import { isSectionCollapsed, useRightPanePrefs } from "./rightPanePrefs";
import type { RightPaneActions } from "./types";

const ACTIVE_STAGE_STATUSES = new Set(["running", "waiting_gate"]);

/** 行の状態表示に再利用する既存の `sessionStatus` / `workflow.status` 翻訳キー。該当しない状態は値をそのまま表示する。 */
const STATUS_KEYS: Record<string, string> = {
  idle: "sessionStatus.idle",
  stopped: "sessionStatus.stopped",
  error: "sessionStatus.error",
  running: "workflow.status.running",
  waiting_gate: "workflow.status.waiting_gate",
  completed: "workflow.status.completed",
  failed: "workflow.status.failed",
  cancelled: "workflow.status.cancelled",
};

/** 稼働時間の表示。60 秒未満は `29秒`、1 時間未満は `02:14`、それ以上は `1:02:14`。 */
export function formatElapsed(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  const pad = (value: number) => String(value).padStart(2, "0");
  if (hours > 0) return `${hours}:${pad(minutes)}:${pad(seconds)}`;
  if (minutes > 0) return `${pad(minutes)}:${pad(seconds)}`;
  return `${seconds}秒`;
}

function useNow(active: boolean): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [active]);
  return now;
}

interface AgentRow {
  id: string;
  title: string;
  status: string;
  driverId: string;
  model?: string;
  effort?: string;
  startedAtMs: number;
  finishedAtMs?: number;
  sessionId?: string;
  /** 停止操作の対象。セッションは `session.stop`、ワークフローは `workflow.cancel` を親へ依頼する。 */
  stop?: { kind: "session"; id: string } | { kind: "workflow"; id: string };
}

function sessionRow(session: SessionSummary): AgentRow {
  return {
    id: `session:${session.session_id}`,
    title: session.harness_role ? `${session.title} (${session.harness_role})` : session.title,
    status: session.status,
    driverId: session.driver_id,
    model: session.model_override,
    effort: session.reasoning_effort,
    startedAtMs: session.last_turn_started_at_ms ?? session.created_at_ms,
    finishedAtMs: session.status === "running" ? undefined : session.updated_at_ms,
    sessionId: session.session_id,
    stop: session.status === "running" ? { kind: "session", id: session.session_id } : undefined,
  };
}

function splitRows(
  childSessions: SessionSummary[],
  workflowRuns: WorkflowRunDetail[],
  allSessions: SessionSummary[] = childSessions,
) {
  const active: AgentRow[] = [];
  const past: AgentRow[] = [];
  for (const session of childSessions) {
    if (!session.parent_session_id) continue;
    (session.status === "running" ? active : past).push(sessionRow(session));
  }
  const runningChildIds = new Set(
    childSessions.filter((s) => s.parent_session_id && s.status === "running").map((s) => s.session_id),
  );
  const sessionsById = new Map(allSessions.map((s) => [s.session_id, s]));
  for (const run of workflowRuns) {
    const runActive = run.status === "running" || run.status === "waiting_gate";
    if (!runActive) {
      past.push({
        id: `workflow:${run.workflow_run_id}`,
        title: run.display_name,
        status: run.status,
        driverId: run.stages[0]?.driver_id ?? "",
        startedAtMs: run.created_at_ms,
        finishedAtMs: run.finished_at_ms ?? run.updated_at_ms,
      });
      continue;
    }
    for (const stage of run.stages) {
      if (!ACTIVE_STAGE_STATUSES.has(stage.status)) continue;
      if (stage.session_id && runningChildIds.has(stage.session_id)) continue;
      const stageSession = stage.session_id ? sessionsById.get(stage.session_id) : undefined;
      active.push({
        id: `stage:${run.workflow_run_id}:${stage.stage_id}`,
        title: `${run.display_name} / ${stage.display_name}`,
        status: stage.status,
        driverId: stage.driver_id,
        model: stageSession?.model_override,
        effort: stageSession?.reasoning_effort,
        startedAtMs: stage.started_at_ms ?? run.created_at_ms,
        sessionId: stage.session_id,
        stop: { kind: "workflow", id: run.workflow_run_id },
      });
    }
  }
  active.sort((a, b) => a.startedAtMs - b.startedAtMs);
  past.sort((a, b) => (b.finishedAtMs ?? 0) - (a.finishedAtMs ?? 0));
  return { active, past };
}

/** `rootId` 自身と、`parent_session_id` をたどってその子孫になるセッション ID の集合。親子の循環があっても停止する。 */
export function sessionFamilyIds(sessions: SessionSummary[], rootId: string): Set<string> {
  const children = new Map<string, string[]>();
  for (const session of sessions) {
    const parentId = session.parent_session_id;
    if (!parentId) continue;
    let list = children.get(parentId);
    if (!list) {
      list = [];
      children.set(parentId, list);
    }
    list.push(session.session_id);
  }
  const family = new Set([rootId]);
  const queue = [rootId];
  for (let i = 0; i < queue.length; i++) {
    for (const child of children.get(queue[i]) ?? []) {
      if (family.has(child)) continue;
      family.add(child);
      queue.push(child);
    }
  }
  return family;
}

/**
 * アクティブセッション配下の稼働中の子孫セッション・ワークフローステージと、直下に折りたたみの「以前のエージェント / 完了タスク」一覧。
 * ワークフローは、ステージがこのセッションまたは子孫に紐づくランと、このセッション自身が属するランだけを表示する。
 */
export function SubagentsTasksSection({
  workspaceId,
  activeSessionId,
  sessions,
  workflowRuns,
  actions,
}: {
  workspaceId: string;
  activeSessionId: string;
  sessions: SessionSummary[];
  workflowRuns: WorkflowRunDetail[];
  actions: RightPaneActions;
}) {
  const { t } = useTranslation();
  const action = useAction();
  const menu = useRowMenu();
  const clearErrorRef = useRef(action.clearError);
  clearErrorRef.current = action.clearError;
  const closeMenu = menu.close;
  // セッション切替時は旧セッションの停止エラーとコンテキストメニューをリセットする。
  useEffect(() => {
    clearErrorRef.current();
    closeMenu();
  }, [activeSessionId, closeMenu]);
  const familyIds = sessionFamilyIds(sessions, activeSessionId);
  const runId = sessions.find((session) => session.session_id === activeSessionId)?.workflow_run_id;
  const { active, past } = splitRows(
    sessions.filter((session) => session.session_id !== activeSessionId && familyIds.has(session.session_id)),
    workflowRuns.filter(
      (run) =>
        run.workflow_run_id === runId ||
        run.stages.some((stage) => stage.session_id !== undefined && familyIds.has(stage.session_id)),
    ),
    sessions,
  );
  const collapsed = isSectionCollapsed(useRightPanePrefs(), "subagents");
  const now = useNow(active.length > 0 && !collapsed);

  const open = (row: AgentRow) => {
    if (row.sessionId) actions.openPanel(workspaceId, { kind: "session", sessionId: row.sessionId });
  };
  const stop = (row: AgentRow) => {
    const target = row.stop;
    if (!target) return;
    void action.run(() =>
      target.kind === "session" ? actions.stopSession(target.id) : actions.cancelWorkflow(target.id),
    );
  };
  const menuItems = (row: AgentRow): ContextMenuItem[] => [
    { id: "open", label: t("rightPane.open", { defaultValue: "開く" }), icon: "chat", disabled: !row.sessionId, onSelect: () => open(row) },
    { id: "stop", label: t("sidebar.stopSession"), icon: "stop", danger: true, disabled: !row.stop, onSelect: () => stop(row) },
  ];

  const renderRow = (row: AgentRow, live: boolean) => {
    const openMenu = (e: MouseEvent<HTMLElement>) => menu.openAt(e, menuItems(row));
    const elapsed = (live ? now : (row.finishedAtMs ?? row.startedAtMs)) - row.startedAtMs;
    const modelLabel = formatSessionModelEffort(row.model, row.effort, row.driverId);
    return (
      <li key={row.id} className="nx-ri-row" data-agent-row={row.id} onContextMenu={openMenu}>
        <span className="nx-ri-row-icon">
          <ModelIcon model={row.model} driverId={row.driverId} size={16} />
        </span>
        <button type="button" className="nx-ri-row-main" disabled={!row.sessionId} onClick={() => open(row)}>
          <span className="nx-ri-row-title">{row.title}</span>
          {modelLabel && <span className="nx-ri-row-model">{modelLabel}</span>}
          <span className="nx-ri-row-sub">
            <span className="nx-ri-status" data-status={row.status}>
              {STATUS_KEYS[row.status] ? t(STATUS_KEYS[row.status]) : row.status}
            </span>
            {" · "}
            <span className="nx-ri-elapsed mono">{formatElapsed(elapsed)}</span>
          </span>
        </button>
        <RowMenuButton label={t("rightPane.rowMenu", { name: row.title, defaultValue: "{{name}} の操作" })} onOpen={openMenu} />
      </li>
    );
  };

  return (
    <InspectorSection
      section="subagents"
      title={t("rightPane.subagentsTitle", { defaultValue: "サブエージェント・タスク" })}
      count={active.length}
    >
      <InspectorError error={action.error} />
      {active.length === 0 ? (
        <p className="nx-ri-empty">{t("rightPane.subagentsEmpty", { defaultValue: "稼働中のサブエージェントはありません。" })}</p>
      ) : (
        <ul className="nx-ri-list">{active.map((row) => renderRow(row, true))}</ul>
      )}
      <InspectorSection
        section="pastAgents"
        title={t("rightPane.pastAgentsTitle", { count: past.length, defaultValue: "以前のエージェント / 完了タスク ({{count}})" })}
      >
        {past.length === 0 ? (
          <p className="nx-ri-empty">{t("rightPane.pastAgentsEmpty", { defaultValue: "履歴はありません。" })}</p>
        ) : (
          <ul className="nx-ri-list">{past.map((row) => renderRow(row, false))}</ul>
        )}
      </InspectorSection>
      {menu.element}
    </InspectorSection>
  );
}
