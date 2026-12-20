import type { SessionSummary, WorkflowRunDetail } from "@nexum/rpc-types";
import { useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { useTranslation } from "react-i18next";
import type { ContextMenuItem } from "../components/ContextMenu";
import { ModelIcon } from "../components/ModelIcon";
import { useAction } from "../components/useAction";
import { formatPeerScopedId, parsePeerScopedId, type SessionTimeline, type ToolCallView } from "../core-store";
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
  startedAtMs?: number;
  finishedAtMs?: number;
  sessionId?: string;
  /** 停止操作の対象。セッションは `session.stop`、ワークフローは `workflow.cancel` を親へ依頼する。 */
  stop?: { kind: "session"; id: string } | { kind: "workflow"; id: string };
  /** 会話から抽出した行だけが持つ補足。遷移・停止の操作対象はない。 */
  timeline?: { detail?: string; count?: number; linkedSessionId?: string };
}

export type TaskStatus = "in_progress" | "pending" | "done" | "skipped" | "failed";

export interface TaskEntry {
  title: string;
  status: TaskStatus;
}

type ToolArgs = Record<string, unknown>;

const TASK_STATUSES: Record<string, TaskStatus> = {
  in_progress: "in_progress",
  pending: "pending",
  done: "done",
  completed: "done",
  skipped: "skipped",
  failed: "failed",
};

/** 呼び出しごとに全件を渡すタスクツールの、一覧とタイトルの引数名。 */
const SNAPSHOT_TOOLS: Record<string, { list: string; title: string }> = {
  update_steps: { list: "steps", title: "title" },
  TodoWrite: { list: "todos", title: "content" },
  todo_write: { list: "todos", title: "content" },
  update_plan: { list: "plan", title: "step" },
};

const SHELL_TOOLS = new Set(["run_command", "Bash", "shell_exec", "exec_command", "command_execution"]);
const WORKER_SCRIPT = /invoke_(?:agent|codex|api_worker)\.py\b/;

function parseArgs(call: ToolCallView): ToolArgs {
  try {
    const value: unknown = JSON.parse(call.argumentsJson);
    return value !== null && typeof value === "object" ? (value as ToolArgs) : {};
  } catch {
    return {};
  }
}

function text(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

function taskStatus(value: unknown): TaskStatus {
  return TASK_STATUSES[String(value)] ?? "pending";
}

/** サブエージェント起動ツールの表示内容。起動ツールでなければ `null`。 */
function describeSubagent(call: ToolCallView): (Pick<AgentRow, "title" | "model"> & { detail?: string; count?: number }) | null {
  switch (call.toolName) {
    case "invoke_subagent": {
      const args = parseArgs(call);
      return { title: text(args.Role) ?? text(args.TypeName) ?? "", model: text(args.Model) };
    }
    case "swarm": {
      const args = parseArgs(call);
      if (args.action !== "add") return null;
      const name = text(args.name);
      const count = Math.max(Number(args.n) || 1, Array.isArray(args.tasks) ? args.tasks.length : 1);
      return { title: name ? `@${name}` : "", model: text(args.model), count: count > 1 ? count : undefined };
    }
    case "Agent":
    case "Task": {
      const args = parseArgs(call);
      const description = text(args.description);
      const type = text(args.subagent_type);
      return { title: description ?? type ?? "", model: text(args.model), detail: description && type };
    }
  }
  if (!SHELL_TOOLS.has(call.toolName) || !WORKER_SCRIPT.test(call.argumentsJson)) return null;
  const args = parseArgs(call);
  const command = text(args.command) ?? text(args.CommandLine) ?? "";
  // スクリプト名を含むだけの閲覧・検索コマンドは、起動に必須の引数がないため対象外になる。
  const worker = WORKER_SCRIPT.test(command) && /--(?:role|provider)[=\s]+["']?([\w-]+)/.exec(command);
  if (!worker) return null;
  return { title: [worker[1], text(args.toolSummary) ?? text(args.description)].filter(Boolean).join(": ") };
}

/**
 * 会話のツール呼び出しから、最新のタスク一覧とサブエージェントを抽出する。
 * 子セッションの接続通知は、`knownFamilySessionIds` に含まれず既存の行で表示できないものだけを補う。
 */
export function extractTimelineSubagentsAndTasks(
  timeline: SessionTimeline | undefined,
  activeSession: SessionSummary | undefined,
  knownFamilySessionIds: ReadonlySet<string>,
): { tasks: TaskEntry[]; active: AgentRow[]; past: AgentRow[] } {
  let tasks: (TaskEntry & { id?: string })[] = [];
  let createdTasks = 0;
  const active: AgentRow[] = [];
  const past: AgentRow[] = [];
  const linked = new Set<string>();
  const peerId = activeSession && parsePeerScopedId(activeSession.session_id)?.peerId;

  const applyTaskCall = (call: ToolCallView) => {
    if (call.status === "error") return;
    const snapshot = SNAPSHOT_TOOLS[call.toolName];
    if (snapshot) {
      const list = parseArgs(call)[snapshot.list];
      if (!Array.isArray(list)) return;
      tasks = (list as ToolArgs[]).map((item) => ({
        title: text(item[snapshot.title]) ?? "",
        status: taskStatus(item.status),
      }));
    } else if (call.toolName === "TaskCreate") {
      createdTasks += 1;
      // 採番された ID は実行結果にだけ含まれる。
      const id = /Task #(\w+)/.exec(call.summary ?? call.output)?.[1] ?? String(createdTasks);
      tasks.push({ id, title: text(parseArgs(call).subject) ?? "", status: "pending" });
    } else if (call.toolName === "TaskUpdate") {
      const args = parseArgs(call);
      const id = String(args.taskId);
      if (args.status === "deleted") {
        tasks = tasks.filter((task) => task.id !== id);
        return;
      }
      tasks = tasks.map((task) =>
        task.id === id
          ? {
              id,
              title: text(args.subject) ?? task.title,
              status: args.status === undefined ? task.status : taskStatus(args.status),
            }
          : task,
      );
    }
  };

  for (const item of timeline?.items ?? []) {
    if (item.type === "notice") {
      if (item.notice.kind !== "subagent_linked") continue;
      const { childSessionId, role } = item.notice;
      // 接続先 PC の会話に含まれる子セッション ID は、一覧側と違いピアのスコープが付いていない。
      const sessionId = peerId ? formatPeerScopedId(peerId, childSessionId) : childSessionId;
      if (knownFamilySessionIds.has(sessionId) || linked.has(sessionId)) continue;
      linked.add(sessionId);
      past.push({
        id: `linked:${sessionId}`,
        title: role ?? "",
        status: "",
        driverId: "",
        timeline: { linkedSessionId: childSessionId },
      });
      continue;
    }
    const turn = timeline?.turns[item.turnId];
    if (!turn) continue;
    for (const part of turn.parts) {
      if (part.kind !== "tool") continue;
      const call = turn.toolCalls[part.callId];
      if (!call) continue;
      applyTaskCall(call);
      const subagent = describeSubagent(call);
      if (!subagent) continue;
      const row: AgentRow = {
        id: `tool:${item.turnId}:${call.callId}`,
        title: subagent.title,
        status: "running",
        driverId: SHELL_TOOLS.has(call.toolName) ? "" : (activeSession?.driver_id ?? ""),
        model: subagent.model === "inherit" ? undefined : subagent.model,
        startedAtMs: part.startedAtMs ?? turn.startedAtMs,
        timeline: { detail: subagent.detail, count: subagent.count },
      };
      if (call.status !== "running") {
        past.push({ ...row, status: call.status === "ok" ? "completed" : "failed", finishedAtMs: part.updatedAtMs });
      } else if (turn.running && activeSession?.status === "running") {
        active.push(row);
      } else {
        past.push({ ...row, status: "cancelled", finishedAtMs: turn.finishedAtMs ?? part.updatedAtMs });
      }
    }
  }
  return { tasks: tasks.map(({ title, status }) => ({ title, status })), active, past };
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

const TASK_TONES: Record<TaskStatus, string> = {
  in_progress: "running",
  pending: "stopped",
  done: "done",
  skipped: "stopped",
  failed: "error",
};

function TaskRow({ task }: { task: TaskEntry }) {
  const { t } = useTranslation();
  return (
    <li className="nx-ri-row nx-ri-task" data-task-status={task.status}>
      <span className="tone-dot" data-tone={TASK_TONES[task.status]} />
      <span className="nx-ri-task-title">{task.title}</span>
      <span className="nx-ri-task-status">{t(`inspector.subagents.taskStatus.${task.status}`)}</span>
    </li>
  );
}

/**
 * アクティブセッション配下の稼働中エージェント・ワークフローステージ、会話中のタスク進捗、
 * 直下に折りたたみの「以前のエージェント / 完了タスク」一覧。
 * エージェントは子孫セッションと、会話中のツール呼び出しで起動されたものを合わせて表示する。
 * ワークフローは、ステージがこのセッションまたは子孫に紐づくランと、このセッション自身が属するランだけを表示する。
 */
export function SubagentsTasksSection({
  workspaceId,
  activeSessionId,
  activeTimeline,
  sessions,
  workflowRuns,
  actions,
}: {
  workspaceId: string;
  activeSessionId: string;
  activeTimeline?: SessionTimeline;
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
  const familyIds = useMemo(() => sessionFamilyIds(sessions, activeSessionId), [sessions, activeSessionId]);
  const activeSession = sessions.find((session) => session.session_id === activeSessionId);
  const runId = activeSession?.workflow_run_id;
  const extracted = useMemo(
    () => extractTimelineSubagentsAndTasks(activeTimeline, activeSession, familyIds),
    [activeTimeline, activeSession, familyIds],
  );
  const rows = splitRows(
    sessions.filter((session) => session.session_id !== activeSessionId && familyIds.has(session.session_id)),
    workflowRuns.filter(
      (run) =>
        run.workflow_run_id === runId ||
        run.stages.some((stage) => stage.session_id !== undefined && familyIds.has(stage.session_id)),
    ),
    sessions,
  );
  const active = [...rows.active, ...extracted.active].sort((a, b) => (a.startedAtMs ?? 0) - (b.startedAtMs ?? 0));
  const past = [...rows.past, ...extracted.past].sort((a, b) => (b.finishedAtMs ?? 0) - (a.finishedAtMs ?? 0));
  const { tasks } = extracted;
  const openTasks = tasks.filter((task) => task.status === "in_progress" || task.status === "pending");
  const closedTasks = tasks.filter((task) => !openTasks.includes(task));
  const doneCount = tasks.filter((task) => task.status === "done").length;
  const activeCount = active.length + tasks.filter((task) => task.status === "in_progress").length;
  const collapsed = isSectionCollapsed(useRightPanePrefs(), "subagents");
  const now = useNow(active.some((row) => row.startedAtMs !== undefined) && !collapsed);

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
    const elapsed =
      row.startedAtMs === undefined ? null : (live ? now : (row.finishedAtMs ?? row.startedAtMs)) - row.startedAtMs;
    const modelLabel =
      row.timeline && !row.model ? "" : formatSessionModelEffort(row.model, row.effort, row.driverId);
    const description = [row.timeline?.detail, modelLabel].filter(Boolean).join(" · ");
    const linkedSessionId = row.timeline?.linkedSessionId;
    return (
      <li key={row.id} className="nx-ri-row" data-agent-row={row.id} onContextMenu={row.timeline ? undefined : openMenu}>
        <span className="nx-ri-row-icon">
          <ModelIcon model={row.model} driverId={row.driverId} size={16} />
        </span>
        <button type="button" className="nx-ri-row-main" disabled={!row.sessionId} onClick={() => open(row)}>
          <span className="nx-ri-row-title">
            {row.title || t("inspector.subagents.toolSubagent")}
            {row.timeline?.count && <span className="tag">×{row.timeline.count}</span>}
          </span>
          {description && <span className="nx-ri-row-model">{description}</span>}
          {linkedSessionId ? (
            <span className="nx-ri-row-sub">{t("agent.subagent", { session: linkedSessionId })}</span>
          ) : (
            <span className="nx-ri-row-sub">
              <span className="nx-ri-status" data-status={row.status}>
                {STATUS_KEYS[row.status] ? t(STATUS_KEYS[row.status]) : row.status}
              </span>
              {elapsed !== null && (
                <>
                  {" · "}
                  <span className="nx-ri-elapsed mono">{formatElapsed(elapsed)}</span>
                </>
              )}
            </span>
          )}
        </button>
        {!row.timeline && (
          <RowMenuButton label={t("rightPane.rowMenu", { name: row.title, defaultValue: "{{name}} の操作" })} onOpen={openMenu} />
        )}
      </li>
    );
  };

  return (
    <InspectorSection
      section="subagents"
      title={t("rightPane.subagentsTitle", { defaultValue: "サブエージェント・タスク" })}
      count={activeCount || past.length + tasks.length}
    >
      <div className="nx-ri-subagents" data-idle={activeCount === 0}>
        <InspectorError error={action.error} />
        {active.length > 0 && <ul className="nx-ri-list">{active.map((row) => renderRow(row, true))}</ul>}
        {active.length === 0 && tasks.length === 0 && (
          <p className="nx-ri-empty">{t("rightPane.subagentsEmpty", { defaultValue: "稼働中のサブエージェントはありません。" })}</p>
        )}
        {tasks.length > 0 && (
          <p className="nx-ri-task-heading">
            {t("inspector.subagents.tasksHeading", { done: doneCount, total: tasks.length })}
          </p>
        )}
        {openTasks.length > 0 && (
          <ul className="nx-ri-list">
            {openTasks.map((task, index) => (
              <TaskRow key={index} task={task} />
            ))}
          </ul>
        )}
        <InspectorSection
          section="pastAgents"
          title={t("rightPane.pastAgentsTitle", {
            count: past.length + closedTasks.length,
            defaultValue: "以前のエージェント / 完了タスク ({{count}})",
          })}
        >
          {past.length + closedTasks.length === 0 ? (
            <p className="nx-ri-empty">{t("rightPane.pastAgentsEmpty", { defaultValue: "履歴はありません。" })}</p>
          ) : (
            <ul className="nx-ri-list">
              {closedTasks.map((task, index) => (
                <TaskRow key={`task:${index}`} task={task} />
              ))}
              {past.map((row) => renderRow(row, false))}
            </ul>
          )}
        </InspectorSection>
        {menu.element}
      </div>
    </InspectorSection>
  );
}
