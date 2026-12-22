import type { SessionSummary, WorkflowRunDetail } from "@nexum/rpc-types";
import { useDeferredValue, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { useTranslation } from "react-i18next";
import type { ContextMenuItem } from "../components/ContextMenu";
import { ModelIcon } from "../components/ModelIcon";
import { useAction } from "../components/useAction";
import { formatPeerScopedId, parsePeerScopedId, type SessionTimeline, type ToolCallView, type TurnView } from "../core-store";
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

const TASK_TOOL_NAMES = new Set(["update_steps", "TodoWrite", "todo_write", "update_plan", "TaskCreate", "TaskUpdate"]);
const SUBAGENT_TOOL_NAMES = new Set(["invoke_subagent", "swarm", "Agent", "Task"]);
const LIFECYCLE_TOOL_NAMES = new Set([
  "manage_subagents",
  "swarm",
  "manage_task",
  "TaskStop",
  "KillShell",
  "TaskOutput",
  "BashOutput",
]);
const SHELL_TOOLS = new Set(["run_command", "Bash", "shell_exec", "exec_command", "command_execution"]);
const WORKER_SCRIPT = /invoke_(?:agent|codex|api_worker)\.py\b/;
const ASYNC_AGENT_LAUNCHED_RE = /\bAsync agent launched\b/i;
const SYNC_EXIT_CODE_RE = /\bCommand exited with code (\d+)/i;
const BG_SHELL_OUTPUT_RE =
  /\b(?:running in background|started in background|background(?:ed)?\s+task|backgroundTaskId|background_task_id|task[_ ]?id\s*[:=]|command[_ ]?id\s*[:=])\b/i;
const TRACKING_ID_KV_RE =
  /(?:conversation[_ ]?id|agent[_ ]?id|background[_ ]?task[_ ]?id|task[_ ]?id|shell[_ ]?id|command[_ ]?id|session[_ ]?id)["']?\s*[:=]\s*["']?([A-Za-z0-9][A-Za-z0-9._:-]{1,})/gi;
const TASK_ID_TAG_RE = /<task-id>\s*([^<\s]+)\s*<\/task-id>/gi;
const BG_TASK_ID_PHRASE_RE = /\bbackground\s+task(?:\s+id)?\s*[:#]?\s*([A-Za-z0-9][A-Za-z0-9._:-]{5,})/gi;
const TASK_NOTIFICATION_RE = /<task-notification>([\s\S]*?)<\/task-notification>/gi;
const STATUS_TAG_RE = /<status>\s*([^<\s]+)\s*<\/status>/i;
const IGNORED_TRACKING_IDS = new Set([
  "true",
  "false",
  "null",
  "undefined",
  "none",
  "ok",
  "running",
  "completed",
  "failed",
  "error",
  "cancelled",
  "canceled",
]);
const TRACKING_JSON_KEYS = [
  "conversationId",
  "conversation_id",
  "agentId",
  "agent_id",
  "task_id",
  "taskId",
  "TaskId",
  "backgroundTaskId",
  "background_task_id",
  "shell_id",
  "shellId",
  "commandId",
  "command_id",
];

const DYNAMIC_TOOL = /^(?:mcp_dynamic_agents_|mcp__dynamic_agents__|mcp:dynamic_agents:|dynamic_agents\/)(\w+)$/;
const WORKER_OPS = new Set([
  "start_worker", "focused_audit", "continue_worker", "poll_worker", "reply_worker_request", "worker_status", "stop_worker",
]);

function parseDynamicAgentsCall(toolName: string, outerArgs: ToolArgs) {
  const wrapped = toolName === "call_mcp_tool";
  if (wrapped && outerArgs.ServerName !== "dynamic_agents") return;
  const op = wrapped ? text(outerArgs.ToolName) : DYNAMIC_TOOL.exec(toolName)?.[1];
  if (!op || !WORKER_OPS.has(op)) return;
  let args = wrapped ? outerArgs.Arguments : outerArgs;
  if (typeof args === "string") {
    try {
      args = JSON.parse(args);
    } catch {
      args = {};
    }
  }
  const innerArgs = args && typeof args === "object" ? (args as ToolArgs) : {};
  return { op, innerArgs, outerArgs };
}

function workerResult(call: ToolCallView): ToolArgs {
  let fragment = "";
  for (const raw of [call.output, call.summary]) {
    if (!raw?.trimStart().startsWith("{")) continue;
    try {
      return JSON.parse(raw);
    } catch {
      if (raw.length > fragment.length) fragment = raw;
    }
  }
  // 途中で切れた応答では閉じ引用符まで残った値だけを同じオブジェクト内で拾う。
  const fields = (part: string): ToolArgs =>
    Object.fromEntries(
      Array.from(part.matchAll(/(?:^|[,{])\s*"(job_id|state|provider|model|effort)"\s*:\s*"([^"\\]+)"/g), (m) => [m[1], m[2]]),
    );
  const jobs = /"jobs"\s*:\s*\[/.exec(fragment);
  if (!jobs) return fields(fragment);
  return { jobs: fragment.slice(jobs.index + jobs[0].length).split(/[{}]/).map(fields) };
}

function applyWorkerCall(
  dynamic: NonNullable<ReturnType<typeof parseDynamicAgentsCall>>,
  result: ToolArgs,
  call: ToolCallView,
  workers: Map<string, TrackedSubagent>,
  tracked: TrackedState,
  turnId: string,
  startedAtMs?: number,
  at?: number,
) {
  const { op, innerArgs, outerArgs } = dynamic;
  const launch = op === "start_worker" || op === "focused_audit";
  const failed = call.status === "error" || result.isError === true || result.status === "error";
  if (!launch && (call.status !== "ok" || failed)) return;

  const list: ToolArgs[] | undefined = op === "worker_status" && Array.isArray(result.jobs) ? result.jobs : undefined;
  for (const job of list ?? [result]) {
    if (!job || (list && !text(job.state))) continue;
    const id = list ? text(job.job_id) : text(innerArgs.job_id) ?? text(job.job_id);
    if (!launch && !id) continue;
    const key = id ? "job:" + id : "call:" + call.callId;
    let entry = workers.get(key);
    if (launch) {
      const provider = text(job.provider) ?? text(innerArgs.provider);
      const previous = entry?.row;
      const row: AgentRow = {
        id: "dynamic_agents:" + key,
        title: text(innerArgs.toolSummary) ?? text(outerArgs.toolSummary) ?? text(innerArgs.owner) ??
          (op === "focused_audit" ? op : text(innerArgs.decision_id) ?? previous?.title ?? "dynamic_agents"),
        driverId: provider === "codex" ? "acp:codex" : provider === "antigravity" ? "acp:agy" : previous?.driverId ?? "",
        model: text(job.model) ?? text(innerArgs.model) ?? previous?.model,
        effort: text(job.effort) ?? text(innerArgs.effort) ?? previous?.effort,
        status: previous?.status ?? "running",
        startedAtMs: previous?.startedAtMs ?? startedAtMs,
        finishedAtMs: previous?.finishedAtMs,
        timeline: {},
      };
      if (entry) {
        entry.row = row;
      } else {
        entry = { row, turnId, sourceTool: "dynamic_agents", trackingIds: new Set(), done: false };
        workers.set(key, entry);
        tracked.entries.push(entry);
        tracked.pendingCount++;
      }
    }
    if (!entry) continue;
    if (op === "continue_worker") {
      if (entry.done) tracked.pendingCount++;
      entry.done = false;
      entry.turnId = turnId;
      entry.row = { ...entry.row, status: "running", startedAtMs, finishedAtMs: undefined };
    }
    if (entry.done) continue;
    const state = failed ? "failed" : op === "stop_worker" || call.status === "cancelled" ? "cancelled" : job.state;
    if (state === "completed" || state === "failed") finishTracked(tracked, entry, state, at);
    else if (state === "stopped" || state === "cancelled") finishTracked(tracked, entry, "cancelled", at);
    else if (state === "approval_pending" || state === "input_pending") entry.row.status = "waiting_gate";
    else if (state === "starting" || state === "running") entry.row.status = "running";
  }
}

type SubagentSourceTool = "invoke_subagent" | "swarm" | "agent" | "shell";

function isRelevantTool(call: ToolCallView): boolean {
  const name = call.toolName;
  if (name === "call_mcp_tool" || DYNAMIC_TOOL.test(name)) return true;
  if (TASK_TOOL_NAMES.has(name) || SUBAGENT_TOOL_NAMES.has(name) || LIFECYCLE_TOOL_NAMES.has(name)) {
    return true;
  }
  return SHELL_TOOLS.has(name) && WORKER_SCRIPT.test(call.argumentsJson);
}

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

function callOutputText(call: ToolCallView): string {
  return [call.summary, call.output].filter(Boolean).join("\n");
}

function addTrackingId(target: Set<string>, raw: unknown): void {
  const value = text(raw)?.replace(/[.,:;]+$/, "");
  if (!value || value.length < 2 || IGNORED_TRACKING_IDS.has(value.toLowerCase())) return;
  target.add(value);
}

function extractTrackingIds(call: ToolCallView, args: ToolArgs, swarmName?: string): Set<string> {
  const ids = new Set<string>();
  if (swarmName) {
    ids.add(swarmName);
    ids.add(`@${swarmName}`);
  }
  const combined = callOutputText(call);
  for (const raw of [call.output, call.summary]) {
    if (!raw) continue;
    try {
      const parsed: unknown = JSON.parse(raw);
      if (parsed && typeof parsed === "object") {
        const obj = parsed as Record<string, unknown>;
        for (const key of TRACKING_JSON_KEYS) addTrackingId(ids, obj[key]);
      }
    } catch {
      // JSON でない出力は正規表現抽出へフォールバックする。
    }
  }
  for (const re of [TRACKING_ID_KV_RE, TASK_ID_TAG_RE, BG_TASK_ID_PHRASE_RE]) {
    re.lastIndex = 0;
    let match: RegExpExecArray | null;
    while ((match = re.exec(combined)) !== null) addTrackingId(ids, match[1]);
  }
  // `swarm(add)` で tasks や n を指定した際のワーカー名も追跡対象に加える。
  if (swarmName && call.toolName === "swarm") {
    const count = Math.max(Number(args.n) || 1, Array.isArray(args.tasks) ? args.tasks.length : 1);
    if (count > 1) {
      for (let i = 1; i <= count; i++) {
        ids.add(`${swarmName}-${i}`);
        ids.add(`@${swarmName}-${i}`);
      }
    }
  }
  return ids;
}

function resolveTerminalStatus(content: string): "completed" | "failed" | "cancelled" | null {
  const exitMatch = SYNC_EXIT_CODE_RE.exec(content);
  if (exitMatch) return Number(exitMatch[1]) > 0 ? "failed" : "completed";
  if (/\b(?:failed|error)\b/i.test(content) || content.includes("失敗")) return "failed";
  if (/\b(?:killed|cancelled|canceled|stopped|terminated)\b/i.test(content) || content.includes("停止")) return "cancelled";
  if (/\b(?:completed|finished|done|exited|success)\b/i.test(content) || content.includes("完了") || content.includes("終了")) {
    return "completed";
  }
  return null;
}

function stopReasonToStatus(reason: string | undefined): "completed" | "failed" | "cancelled" {
  if (reason === "error") return "failed";
  if (reason === "cancelled") return "cancelled";
  return "completed";
}

function isAsyncSubagentLaunch(
  sourceTool: SubagentSourceTool,
  call: ToolCallView,
  args: ToolArgs,
): { async: boolean; syncFailed?: boolean } {
  const combined = callOutputText(call);
  switch (sourceTool) {
    case "invoke_subagent":
    case "swarm":
      return { async: true };
    case "agent":
      return { async: args.run_in_background === true || ASYNC_AGENT_LAUNCHED_RE.test(combined) };
    case "shell": {
      const exitMatch = SYNC_EXIT_CODE_RE.exec(combined);
      if (exitMatch) return { async: false, syncFailed: Number(exitMatch[1]) > 0 };
      const isBg = args.run_in_background === true || args.IsDaemon === true || BG_SHELL_OUTPUT_RE.test(combined);
      return { async: isBg };
    }
  }
}

/** サブエージェント起動ツールの表示内容。起動ツールでなければ `null`。 */
function describeSubagent(
  call: ToolCallView,
  args: ToolArgs,
): (Pick<AgentRow, "title" | "model"> & { detail?: string; count?: number; sourceTool: SubagentSourceTool; swarmName?: string }) | null {
  switch (call.toolName) {
    case "invoke_subagent":
      return {
        title: text(args.Role) ?? text(args.TypeName) ?? "",
        model: text(args.Model),
        sourceTool: "invoke_subagent",
      };
    case "swarm": {
      if (args.action !== "add") return null;
      const name = text(args.name);
      const count = Math.max(Number(args.n) || 1, Array.isArray(args.tasks) ? args.tasks.length : 1);
      return {
        title: name ? `@${name}` : "",
        model: text(args.model),
        count: count > 1 ? count : undefined,
        sourceTool: "swarm",
        swarmName: name,
      };
    }
    case "Agent":
    case "Task": {
      const description = text(args.description);
      const type = text(args.subagent_type);
      return {
        title: description ?? type ?? "",
        model: text(args.model),
        detail: description && type,
        sourceTool: "agent",
      };
    }
  }
  if (!SHELL_TOOLS.has(call.toolName) || !WORKER_SCRIPT.test(call.argumentsJson)) return null;
  const command = text(args.command) ?? text(args.CommandLine) ?? "";
  // スクリプト名を含むだけの閲覧・検索コマンドは、起動に必須の引数がないため対象外になる。
  const worker = WORKER_SCRIPT.test(command) && /--(?:role|provider)[=\s]+["']?([\w-]+)/.exec(command);
  if (!worker) return null;
  return {
    title: [worker[1], text(args.toolSummary) ?? text(args.description)].filter(Boolean).join(": "),
    sourceTool: "shell",
  };
}

interface TrackedSubagent {
  row: AgentRow;
  turnId: string;
  sourceTool: SubagentSourceTool | "dynamic_agents";
  trackingIds: Set<string>;
  swarmName?: string;
  done: boolean;
}

interface TrackedState {
  entries: TrackedSubagent[];
  pendingCount: number;
}

type TurnDigestEntry =
  | { kind: "message"; text: string; at: number | undefined }
  | {
      kind: "tool";
      call: ToolCallView;
      args: ToolArgs;
      dynamic?: ReturnType<typeof parseDynamicAgentsCall>;
      result?: ToolArgs;
      startedAtMs?: number;
      updatedAtMs?: number;
      subagent: ReturnType<typeof describeSubagent>;
      launch?: ReturnType<typeof isAsyncSubagentLaunch>;
      trackingIds?: Set<string>;
    };

interface TurnDigest {
  entries: TurnDigestEntry[];
  hasTools: boolean;
}

const turnDigestCache = new WeakMap<TurnView, TurnDigest>();

function getTurnDigest(turn: TurnView): TurnDigest {
  const cached = turnDigestCache.get(turn);
  if (cached) return cached;
  const entries: TurnDigestEntry[] = [];
  let hasTools = false;
  if (turn.userMessage) {
    entries.push({ kind: "message", text: turn.userMessage, at: turn.startedAtMs });
  }
  for (const part of turn.parts) {
    if (part.kind === "text" || part.kind === "user") {
      if (part.text) {
        entries.push({ kind: "message", text: part.text, at: part.updatedAtMs ?? part.startedAtMs ?? turn.startedAtMs });
      }
      continue;
    }
    if (part.kind !== "tool") continue;
    const call = turn.toolCalls[part.callId];
    if (!call || !isRelevantTool(call)) continue;
    hasTools = true;
    const args = parseArgs(call);
    const dynamic = parseDynamicAgentsCall(call.toolName, args);
    const subagent = describeSubagent(call, args);
    const launch = subagent && call.status === "ok" ? isAsyncSubagentLaunch(subagent.sourceTool, call, args) : undefined;
    const trackingIds =
      subagent && launch?.async ? extractTrackingIds(call, args, subagent.swarmName) : undefined;
    entries.push({
      kind: "tool",
      call,
      args,
      dynamic,
      result: dynamic ? workerResult(call) : undefined,
      startedAtMs: part.startedAtMs,
      updatedAtMs: part.updatedAtMs,
      subagent,
      launch,
      trackingIds,
    });
  }
  const digest: TurnDigest = { entries, hasTools };
  turnDigestCache.set(turn, digest);
  return digest;
}

function finishTracked(
  state: TrackedState,
  entry: TrackedSubagent,
  status: "completed" | "failed" | "cancelled",
  finishedAtMs?: number,
): void {
  if (entry.done) return;
  entry.done = true;
  state.pendingCount -= 1;
  entry.row = { ...entry.row, status, finishedAtMs: finishedAtMs ?? entry.row.finishedAtMs ?? entry.row.startedAtMs };
}

function matchesTrackingId(entry: TrackedSubagent, id: string): boolean {
  if (entry.trackingIds.has(id)) return true;
  if (entry.swarmName && (id === entry.swarmName || id === `@${entry.swarmName}` || id.startsWith(`${entry.swarmName}-`))) {
    return true;
  }
  return false;
}

function applyMessageCompletion(content: string | undefined, tracked: TrackedState, at: number | undefined): void {
  if (!content || tracked.pendingCount === 0) return;
  if (content.includes("<task-notification>")) {
    TASK_NOTIFICATION_RE.lastIndex = 0;
    let match: RegExpExecArray | null;
    while ((match = TASK_NOTIFICATION_RE.exec(content)) !== null) {
      const block = match[1];
      TASK_ID_TAG_RE.lastIndex = 0;
      const idMatch = TASK_ID_TAG_RE.exec(block);
      const statusMatch = STATUS_TAG_RE.exec(block);
      if (!idMatch || !statusMatch) continue;
      const targetId = idMatch[1].trim();
      const status = resolveTerminalStatus(statusMatch[1]);
      if (!status) continue;
      for (const entry of tracked.entries) {
        if (!entry.done && matchesTrackingId(entry, targetId)) finishTracked(tracked, entry, status, at);
      }
    }
    if (tracked.pendingCount === 0) return;
  }

  // 未完了エントリの ID（長さ 6 以上）が本文に含まれない限り、起動直後判定や行分割を行わない。
  let lines: string[] | null = null;
  let launchChecked = false;
  for (const entry of tracked.entries) {
    if (entry.done) continue;
    for (const id of entry.trackingIds) {
      if (id.length < 6 || !content.includes(id)) continue;
      if (!launchChecked) {
        // 起動直後のテキスト（launched / started in background）での誤完了を避ける。
        if (ASYNC_AGENT_LAUNCHED_RE.test(content) || /\b(?:running in background|started in background)\b/i.test(content)) {
          return;
        }
        launchChecked = true;
      }
      lines ??= content.split(/\r?\n/);
      const matchedLine = lines.find((line) => line.includes(id));
      const status = (matchedLine && resolveTerminalStatus(matchedLine)) ?? resolveTerminalStatus(content);
      if (status) {
        finishTracked(tracked, entry, status, at);
        break;
      }
    }
  }
}

function applyLifecycleTool(
  call: ToolCallView,
  args: ToolArgs,
  tracked: TrackedState,
  at: number | undefined,
): void {
  if (tracked.pendingCount === 0 || call.status === "running" || call.status === "error") return;
  const combined = callOutputText(call);
  switch (call.toolName) {
    case "manage_subagents": {
      const action = text(args.Action)?.toLowerCase();
      if (action === "kill_all") {
        for (const entry of tracked.entries) {
          if (!entry.done && entry.sourceTool === "invoke_subagent") finishTracked(tracked, entry, "cancelled", at);
        }
        return;
      }
      if (action === "kill") {
        const ids = Array.isArray(args.ConversationIds)
          ? args.ConversationIds.map((v) => text(v)).filter((v): v is string => Boolean(v))
          : [text(args.conversationId)].filter((v): v is string => Boolean(v));
        for (const entry of tracked.entries) {
          if (!entry.done && ids.some((id) => matchesTrackingId(entry, id))) finishTracked(tracked, entry, "cancelled", at);
        }
        return;
      }
      if (action === "list") {
        const lines = combined.split(/\r?\n/);
        for (const entry of tracked.entries) {
          if (entry.done || entry.sourceTool !== "invoke_subagent") continue;
          for (const id of entry.trackingIds) {
            const line = lines.find((l) => l.includes(id));
            const status = line ? resolveTerminalStatus(line) : null;
            if (status) {
              finishTracked(tracked, entry, status, at);
              break;
            }
          }
        }
      }
      return;
    }
    case "swarm": {
      const action = text(args.action)?.toLowerCase();
      const name = text(args.name);
      if (action === "kill" && name) {
        for (const entry of tracked.entries) {
          if (!entry.done && entry.sourceTool === "swarm" && matchesTrackingId(entry, name)) {
            finishTracked(tracked, entry, "cancelled", at);
          }
        }
        return;
      }
      if (action === "status") {
        const lines = combined.split(/\r?\n/);
        for (const entry of tracked.entries) {
          if (entry.done || entry.sourceTool !== "swarm" || !entry.swarmName) continue;
          const line = lines.find((l) => l.includes(entry.swarmName!));
          if (!line) continue;
          if (/\b(?:killed|stopped)\b/i.test(line)) finishTracked(tracked, entry, "cancelled", at);
          else if (/\b(?:failed|error)\b/i.test(line)) finishTracked(tracked, entry, "failed", at);
          else if (/\b(?:completed|done)\b/i.test(line)) finishTracked(tracked, entry, "completed", at);
        }
      }
      return;
    }
    case "manage_task": {
      const action = text(args.Action)?.toLowerCase();
      const taskId = text(args.TaskId) ?? text(args.taskId);
      if (action === "kill" && taskId) {
        for (const entry of tracked.entries) {
          if (!entry.done && matchesTrackingId(entry, taskId)) finishTracked(tracked, entry, "cancelled", at);
        }
        return;
      }
      if (action === "status" && taskId) {
        if (/\b(?:still running|status["']?\s*[:=]\s*["']?running)\b/i.test(combined)) return;
        const status = resolveTerminalStatus(combined);
        if (!status) return;
        for (const entry of tracked.entries) {
          if (!entry.done && matchesTrackingId(entry, taskId)) finishTracked(tracked, entry, status, at);
        }
        return;
      }
      if (action === "list") {
        const lines = combined.split(/\r?\n/);
        for (const entry of tracked.entries) {
          if (entry.done) continue;
          for (const id of entry.trackingIds) {
            const line = lines.find((l) => l.includes(id));
            if (!line || /\brunning\b/i.test(line)) continue;
            const status = resolveTerminalStatus(line);
            if (status) {
              finishTracked(tracked, entry, status, at);
              break;
            }
          }
        }
      }
      return;
    }
    case "TaskStop":
    case "KillShell": {
      const targetId = text(args.task_id) ?? text(args.taskId) ?? text(args.shell_id) ?? text(args.shellId) ?? text(args.id);
      if (!targetId) return;
      for (const entry of tracked.entries) {
        if (!entry.done && matchesTrackingId(entry, targetId)) finishTracked(tracked, entry, "cancelled", at);
      }
      return;
    }
    case "TaskOutput":
    case "BashOutput": {
      const targetId =
        text(args.task_id) ?? text(args.taskId) ?? text(args.bash_id) ?? text(args.shell_id) ?? text(args.id);
      if (!targetId) return;
      if (/\b(?:still running|status["']?\s*[:=]\s*["']?(?:running|in_progress))\b/i.test(combined)) return;
      const inferred = resolveTerminalStatus(combined);
      const status = inferred ?? (call.toolName === "TaskOutput" && args.block !== false ? "completed" : null);
      if (!status) return;
      for (const entry of tracked.entries) {
        if (!entry.done && matchesTrackingId(entry, targetId)) finishTracked(tracked, entry, status, at);
      }
      return;
    }
  }
}

/**
 * 会話のツール呼び出しから、最新のタスク一覧とサブエージェントを抽出する。
 * 子セッションの接続通知は、`knownFamilySessionIds` に含まれず既存の行で表示できないものだけを補う。
 */
export function extractTimelineSubagentsAndTasks(
  timeline: SessionTimeline | undefined,
  activeSession: SessionSummary | undefined,
  knownFamilySessionIds: ReadonlySet<string>,
): { tasks: TaskEntry[]; openTasks: TaskEntry[]; closedTasks: TaskEntry[]; tasksArchived: boolean; active: AgentRow[]; past: AgentRow[] } {
  let tasks: (TaskEntry & { id?: string })[] = [];
  let createdTasks = 0;
  let lastTaskTurnId: string | undefined;
  let latestTurnId: string | undefined;
  const active: AgentRow[] = [];
  const past: AgentRow[] = [];
  const tracked: TrackedState = { entries: [], pendingCount: 0 };
  const workers = new Map<string, TrackedSubagent>();
  const linked = new Set<string>();
  const peerId = activeSession && parsePeerScopedId(activeSession.session_id)?.peerId;
  const isImportSession = activeSession?.driver_id.startsWith("import:") ?? false;

  const applyTaskCall = (call: ToolCallView, args: ToolArgs, turnId: string) => {
    if (call.status === "error") return;
    const snapshot = SNAPSHOT_TOOLS[call.toolName];
    if (snapshot) {
      const list = args[snapshot.list];
      if (!Array.isArray(list)) return;
      tasks = (list as ToolArgs[]).map((item) => ({
        title: text(item[snapshot.title]) ?? "",
        status: taskStatus(item.status),
      }));
      lastTaskTurnId = turnId;
    } else if (call.toolName === "TaskCreate") {
      createdTasks += 1;
      // 採番された ID は実行結果にだけ含まれる。
      const id = /Task #(\w+)/.exec(call.summary ?? call.output)?.[1] ?? String(createdTasks);
      tasks.push({ id, title: text(args.subject) ?? "", status: "pending" });
      lastTaskTurnId = turnId;
    } else if (call.toolName === "TaskUpdate") {
      const id = String(args.taskId);
      lastTaskTurnId = turnId;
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
    latestTurnId = item.turnId;
    const digest = getTurnDigest(turn);
    if (tracked.pendingCount === 0 && !digest.hasTools) continue;
    for (const entry of digest.entries) {
      if (entry.kind === "message") {
        if (tracked.pendingCount > 0) {
          applyMessageCompletion(entry.text, tracked, entry.at);
        }
        continue;
      }
      const { call, args, subagent, launch, trackingIds } = entry;
      if (entry.dynamic && entry.result) {
        applyWorkerCall(entry.dynamic, entry.result, call, workers, tracked, item.turnId,
          entry.startedAtMs ?? turn.startedAtMs, entry.updatedAtMs);
        continue;
      }
      applyTaskCall(call, args, item.turnId);
      applyLifecycleTool(call, args, tracked, entry.updatedAtMs ?? entry.startedAtMs);
      if (!subagent) continue;
      const row: AgentRow = {
        id: `tool:${item.turnId}:${call.callId}`,
        title: subagent.title,
        status: "running",
        driverId: SHELL_TOOLS.has(call.toolName) ? "" : (activeSession?.driver_id ?? ""),
        model: subagent.model === "inherit" ? undefined : subagent.model,
        startedAtMs: entry.startedAtMs ?? turn.startedAtMs,
        timeline: { detail: subagent.detail, count: subagent.count },
      };
      if (call.status === "running") {
        if (!isImportSession && turn.running && activeSession?.status === "running") {
          active.push(row);
        } else {
          const fallbackStatus =
            activeSession?.status === "error" ? "failed" : isImportSession ? stopReasonToStatus(turn.stopReason) : "cancelled";
          past.push({ ...row, status: fallbackStatus, finishedAtMs: turn.finishedAtMs ?? entry.updatedAtMs });
        }
        continue;
      }
      if (call.status !== "ok") {
        past.push({
          ...row,
          status: call.status === "cancelled" ? "cancelled" : "failed",
          finishedAtMs: entry.updatedAtMs,
        });
        continue;
      }
      if (!launch?.async) {
        past.push({
          ...row,
          status: launch?.syncFailed ? "failed" : "completed",
          finishedAtMs: entry.updatedAtMs,
        });
        continue;
      }
      tracked.entries.push({
        row,
        turnId: item.turnId,
        sourceTool: subagent.sourceTool,
        trackingIds: trackingIds ?? new Set<string>(),
        swarmName: subagent.swarmName,
        done: false,
      });
      tracked.pendingCount += 1;
    }
  }

  for (const entry of tracked.entries) {
    if (entry.done) {
      past.push(entry.row);
      continue;
    }
    const originTurn = timeline?.turns[entry.turnId];
    if (isImportSession) {
      finishTracked(tracked, entry, stopReasonToStatus(originTurn?.stopReason), originTurn?.finishedAtMs);
      past.push(entry.row);
      continue;
    }
    if (activeSession?.status === "stopped" || activeSession?.status === "error") {
      finishTracked(
        tracked,
        entry,
        activeSession.status === "error" ? "failed" : "cancelled",
        originTurn?.finishedAtMs ?? activeSession.updated_at_ms,
      );
      past.push(entry.row);
      continue;
    }
    // 親ターンの正常終了後も、追跡可能な子は後続の終了通知を待つ。
    const untrackable = entry.sourceTool !== "dynamic_agents" && entry.trackingIds.size === 0 && !entry.swarmName;
    const claudeInterrupted =
      activeSession?.driver_id === "claude-cli" &&
      (originTurn?.stopReason === "cancelled" || originTurn?.stopReason === "error");
    if (originTurn && !originTurn.running && (untrackable || claudeInterrupted)) {
      finishTracked(tracked, entry, originTurn.stopReason === "error" ? "failed" : "cancelled", originTurn.finishedAtMs);
      past.push(entry.row);
    } else {
      active.push(entry.row);
    }
  }

  const plainTasks = tasks.map(({ title, status }) => ({ title, status }));
  const lastTaskTurn = lastTaskTurnId ? timeline?.turns[lastTaskTurnId] : undefined;
  const allTasksClosed = plainTasks.every((task) => task.status !== "in_progress" && task.status !== "pending");
  const movedToNewTurn = lastTaskTurnId !== undefined && latestTurnId !== undefined && lastTaskTurnId !== latestTurnId;
  const sessionStopped = activeSession?.status === "stopped" || activeSession?.status === "error";
  const turnFinishedAllClosed = lastTaskTurn !== undefined && !lastTaskTurn.running && allTasksClosed;
  const tasksArchived = isImportSession || sessionStopped || movedToNewTurn || turnFinishedAllClosed;
  const openTasks = tasksArchived
    ? []
    : plainTasks.filter((task) => task.status === "in_progress" || task.status === "pending");
  const closedTasks = tasksArchived ? plainTasks : plainTasks.filter((task) => !openTasks.includes(task));

  return { tasks: plainTasks, openTasks, closedTasks, tasksArchived, active, past };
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
  const [pastOpenForSession, setPastOpenForSession] = useState<string | null>(null);
  // セッション切替時は旧セッションの停止エラー・コンテキストメニュー・履歴展開状態をリセットする。
  useEffect(() => {
    clearErrorRef.current();
    closeMenu();
    setPastOpenForSession(null);
  }, [activeSessionId, closeMenu]);
  const familyIds = useMemo(() => sessionFamilyIds(sessions, activeSessionId), [sessions, activeSessionId]);
  const activeSession = sessions.find((session) => session.session_id === activeSessionId);
  const pastSessionKey = activeSession?.session_id ?? activeSessionId;
  const pastCollapsed = pastOpenForSession !== pastSessionKey;
  const runId = activeSession?.workflow_run_id;
  const deferredTimeline = useDeferredValue(activeTimeline);
  const extracted = useMemo(
    () => extractTimelineSubagentsAndTasks(deferredTimeline, activeSession, familyIds),
    [deferredTimeline, activeSession, familyIds],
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
  const { tasks, openTasks, closedTasks, tasksArchived } = extracted;
  const showTasks = tasks.length > 0 && !tasksArchived;
  const doneCount = tasks.filter((task) => task.status === "done").length;
  const activeCount = active.length + openTasks.filter((task) => task.status === "in_progress").length;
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
        {active.length === 0 && !showTasks && (
          <p className="nx-ri-empty">{t("rightPane.subagentsEmpty", { defaultValue: "稼働中のサブエージェントはありません。" })}</p>
        )}
        {showTasks && (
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
          collapsed={pastCollapsed}
          onToggle={() => setPastOpenForSession((prev) => (prev === pastSessionKey ? null : pastSessionKey))}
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
