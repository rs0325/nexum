import type { AttentionItem } from "@nexum/rpc-types";

export type AttentionFieldLabelKey =
  | "tool"
  | "command"
  | "cwd"
  | "targetPath"
  | "sql"
  | "database"
  | "classification"
  | "permissions"
  | "stage"
  | "budget"
  | "target"
  | "osUser"
  | "scope"
  | "queuePosition"
  | "activeHolders";

export interface AttentionDetailField {
  labelKey: AttentionFieldLabelKey;
  value: string;
  mono?: boolean;
  /** 件数フォーマットを使う場合の数値（`activeHolders` など）。 */
  count?: number;
}

export interface AttentionDetailBlock {
  labelKey: AttentionFieldLabelKey;
  content: string;
}

export interface AttentionDetailView {
  dangerous: boolean;
  fields: AttentionDetailField[];
  blocks: AttentionDetailBlock[];
  /** 折りたたみ可能な補足パラメータ（構造化テキスト）。生 JSON ではなく整形済みテキストを保持する。 */
  extraParams?: string;
  /** `description` が `tool_name {json}` の生 JSON 形式で、構造化詳細に置き換え可能な場合は true。 */
  hideRawJsonDescription?: boolean;
}

/** UI へそのまま露出すべきでない内部プロトコル・監査用キー。 */
const INTERNAL_KEYS = new Set([
  "request_id",
  "request_method",
  "item_id",
  "call_id",
  "toolCallId",
  "raw_id",
  "non_blocking",
  "workflow_run_id",
  "profile_id",
  "sql_sha256",
  "lease_id",
  "target_id",
  "holder_lease_ids",
  "is_secret",
  "status",
  "kind",
]);

/** ツール引数から主要フィールドとして抽出し済みのキー。 */
const CONSUMED_ARG_KEYS = new Set(["command", "cmd", "cwd", "workdir", "file_path", "path"]);

const MAX_FORMAT_DEPTH = 6;
const MAX_FORMAT_CHARS = 4_000;

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function asRecord(value: unknown): Record<string, unknown> | null {
  return isRecord(value) ? value : null;
}

function nonEmptyString(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

function isEmptyValue(value: unknown): boolean {
  if (value === null || value === undefined) return true;
  if (typeof value === "string") return value.trim().length === 0;
  if (Array.isArray(value)) return value.length === 0;
  if (isRecord(value)) return Object.keys(value).length === 0;
  return false;
}

interface FormatBudget {
  lines: string[];
  chars: number;
  truncated: boolean;
}

function pushBudgetLine(budget: FormatBudget, line: string): boolean {
  if (budget.truncated) return false;
  const separator = budget.lines.length > 0 ? 1 : 0;
  const remaining = MAX_FORMAT_CHARS - budget.chars - separator;
  if (remaining <= 0) {
    budget.truncated = true;
    return false;
  }
  if (line.length > remaining) {
    budget.lines.push(`${line.slice(0, remaining)}…`);
    budget.chars = MAX_FORMAT_CHARS;
    budget.truncated = true;
    return false;
  }
  budget.lines.push(line);
  budget.chars += separator + line.length;
  return true;
}

function formatLines(value: unknown, depth: number, indent: string, budget: FormatBudget): void {
  if (budget.truncated) return;
  if (depth >= MAX_FORMAT_DEPTH) {
    pushBudgetLine(budget, `${indent}…`);
    return;
  }
  if (typeof value === "string") {
    const window = value.slice(0, Math.max(0, MAX_FORMAT_CHARS - budget.chars + 2));
    for (const line of window.split(/\r?\n/)) {
      if (!pushBudgetLine(budget, `${indent}${line}`)) return;
    }
    if (window.length < value.length) budget.truncated = true;
    return;
  }
  if (typeof value === "number" || typeof value === "boolean") {
    pushBudgetLine(budget, `${indent}${String(value)}`);
    return;
  }
  if (Array.isArray(value)) {
    for (const entry of value) {
      if (budget.truncated) return;
      if (isEmptyValue(entry)) continue;
      if (typeof entry === "string" && !entry.includes("\n")) {
        if (!pushBudgetLine(budget, `${indent}- ${entry}`)) return;
      } else if (typeof entry === "number" || typeof entry === "boolean") {
        if (!pushBudgetLine(budget, `${indent}- ${String(entry)}`)) return;
      } else {
        const beforeLen = budget.lines.length;
        const beforeChars = budget.chars;
        if (!pushBudgetLine(budget, `${indent}-`)) return;
        const headerLen = budget.lines.length;
        formatLines(entry, depth + 1, `${indent}  `, budget);
        if (budget.lines.length === headerLen && !budget.truncated) {
          budget.lines.length = beforeLen;
          budget.chars = beforeChars;
        }
      }
    }
    return;
  }
  if (isRecord(value)) {
    for (const [key, entry] of Object.entries(value)) {
      if (budget.truncated) return;
      if (isEmptyValue(entry)) continue;
      if (typeof entry === "string") {
        if (entry.includes("\n")) {
          if (!pushBudgetLine(budget, `${indent}${key}:`)) return;
          formatLines(entry, depth + 1, `${indent}  `, budget);
        } else if (!pushBudgetLine(budget, `${indent}${key}: ${entry}`)) {
          return;
        }
      } else if (typeof entry === "number" || typeof entry === "boolean") {
        if (!pushBudgetLine(budget, `${indent}${key}: ${String(entry)}`)) return;
      } else {
        const beforeLen = budget.lines.length;
        const beforeChars = budget.chars;
        if (!pushBudgetLine(budget, `${indent}${key}:`)) return;
        const headerLen = budget.lines.length;
        formatLines(entry, depth + 1, `${indent}  `, budget);
        // 入れ子の中身がすべて空値だった場合は見出し行だけ残さない。
        if (budget.lines.length === headerLen && !budget.truncated) {
          budget.lines.length = beforeLen;
          budget.chars = beforeChars;
        }
      }
    }
  }
}

/** 任意の構造化値を生 JSON ではなく読みやすいインデント付きテキストへ整形する。 */
export function formatStructuredValue(value: unknown): string | null {
  const budget: FormatBudget = { lines: [], chars: 0, truncated: false };
  formatLines(value, 0, "", budget);
  if (budget.lines.length === 0) return null;
  if (budget.truncated && !budget.lines[budget.lines.length - 1].endsWith("…")) {
    budget.lines[budget.lines.length - 1] = `${budget.lines[budget.lines.length - 1]}…`;
  }
  return budget.lines.join("\n");
}

/** `description` が内蔵ハーネス等の `tool_name {"key":...}` 形式かどうかを判定する。 */
function isRawToolJsonDescription(description: string, toolName: string): boolean {
  const prefix = `${toolName} `;
  if (!description.startsWith(prefix)) return false;
  const tail = description.slice(prefix.length).trim();
  if (!tail.startsWith("{") || !tail.endsWith("}")) return false;
  try {
    return isRecord(JSON.parse(tail));
  } catch {
    return false;
  }
}

function extractLocationPaths(rawLocations: unknown): string | null {
  if (!Array.isArray(rawLocations)) return null;
  const paths: string[] = [];
  for (const loc of rawLocations) {
    if (typeof loc === "string" && loc.trim()) {
      paths.push(loc.trim());
    } else if (isRecord(loc)) {
      const p = nonEmptyString(loc.path);
      if (p) {
        const line = typeof loc.line === "number" && Number.isFinite(loc.line) ? `:${loc.line}` : "";
        paths.push(`${p}${line}`);
      }
    }
  }
  return paths.length > 0 ? paths.join(", ") : null;
}

function extractToolApprovalDetails(item: AttentionItem, parsed: Record<string, unknown>): AttentionDetailView | null {
  const fields: AttentionDetailField[] = [];
  const blocks: AttentionDetailBlock[] = [];
  const dangerous = parsed.is_dangerous === true || parsed.dangerous === true;
  const desc = (item.description ?? "").trim();
  const titleLower = item.title.toLowerCase();

  // DB MCP の SQL 書込承認
  const sql = nonEmptyString(parsed.sql);
  if (parsed.kind === "sql_write_approval" || sql) {
    const profileName = nonEmptyString(parsed.profile_name);
    if (profileName && !titleLower.includes(profileName.toLowerCase())) {
      fields.push({ labelKey: "database", value: profileName, mono: true });
    }
    const classification = nonEmptyString(parsed.classification);
    if (classification) {
      fields.push({ labelKey: "classification", value: classification, mono: true });
    }
    if (sql && sql !== desc) {
      blocks.push({ labelKey: "sql", content: sql });
    }
    return dangerous || fields.length > 0 || blocks.length > 0 ? { dangerous, fields, blocks } : null;
  }

  const toolName = nonEmptyString(parsed.tool_name);
  const hideRawJsonDescription = Boolean(toolName && isRawToolJsonDescription(desc, toolName));

  if (toolName && !titleLower.includes(toolName.toLowerCase())) {
    fields.push({ labelKey: "tool", value: toolName, mono: true });
  }

  const args = asRecord(parsed.input) ?? asRecord(parsed.arguments) ?? asRecord(parsed.rawInput);

  const command = nonEmptyString(parsed.command) ?? nonEmptyString(args?.command) ?? nonEmptyString(args?.cmd);
  if (command && (hideRawJsonDescription || (desc !== command && desc !== `Command: ${command}`))) {
    blocks.push({ labelKey: "command", content: command });
  }

  const cwd = nonEmptyString(parsed.cwd) ?? nonEmptyString(args?.cwd) ?? nonEmptyString(args?.workdir);
  if (cwd && (hideRawJsonDescription || (desc !== cwd && desc !== `cwd: ${cwd}`))) {
    fields.push({ labelKey: "cwd", value: cwd, mono: true });
  }

  const targetPath =
    nonEmptyString(parsed.grant_root) ??
    nonEmptyString(args?.file_path) ??
    nonEmptyString(args?.path) ??
    extractLocationPaths(parsed.locations);
  if (
    targetPath &&
    (hideRawJsonDescription ||
      (desc !== targetPath && desc !== `Target file: ${targetPath}` && !item.title.includes(targetPath)))
  ) {
    fields.push({ labelKey: "targetPath", value: targetPath, mono: true });
  }

  const permissions = asRecord(parsed.permissions);
  if (permissions) {
    const formatted = formatStructuredValue(permissions);
    if (formatted) {
      blocks.push({ labelKey: "permissions", content: formatted });
    }
  }

  let extraParams: string | undefined;
  if (args) {
    const remaining: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(args)) {
      if (CONSUMED_ARG_KEYS.has(key) || INTERNAL_KEYS.has(key) || isEmptyValue(value)) continue;
      remaining[key] = value;
    }
    const formatted = formatStructuredValue(remaining);
    if (formatted) extraParams = formatted;
  }

  const hasContent = dangerous || fields.length > 0 || blocks.length > 0 || Boolean(extraParams);
  if (!hasContent) return null;
  return {
    dangerous,
    fields,
    blocks,
    extraParams,
    hideRawJsonDescription: hideRawJsonDescription && (fields.length > 0 || blocks.length > 0 || Boolean(extraParams)),
  };
}

function extractLeaseConflictDetails(item: AttentionItem, parsed: Record<string, unknown>): AttentionDetailView | null {
  const fields: AttentionDetailField[] = [];
  const titleLower = item.title.toLowerCase();

  const targetName = nonEmptyString(parsed.target_name);
  if (targetName && !titleLower.includes(targetName.toLowerCase())) {
    fields.push({ labelKey: "target", value: targetName, mono: true });
  }

  const osUser = nonEmptyString(parsed.os_user);
  if (osUser && !titleLower.includes(osUser.toLowerCase())) {
    fields.push({ labelKey: "osUser", value: osUser, mono: true });
  }

  const scope = nonEmptyString(parsed.scope);
  if (scope) {
    fields.push({ labelKey: "scope", value: scope, mono: true });
  }

  if (typeof parsed.queue_position === "number" && Number.isFinite(parsed.queue_position)) {
    fields.push({ labelKey: "queuePosition", value: `#${parsed.queue_position}`, mono: true });
  }

  if (Array.isArray(parsed.holder_lease_ids) && parsed.holder_lease_ids.length > 0) {
    fields.push({
      labelKey: "activeHolders",
      value: String(parsed.holder_lease_ids.length),
      count: parsed.holder_lease_ids.length,
    });
  }

  return fields.length > 0 ? { dangerous: false, fields, blocks: [] } : null;
}

function extractGateDetails(item: AttentionItem, parsed: Record<string, unknown>): AttentionDetailView | null {
  const fields: AttentionDetailField[] = [];
  const desc = item.description ?? "";

  const stageId = nonEmptyString(parsed.stage_id);
  if (stageId && !item.title.includes(stageId) && !desc.includes(stageId)) {
    fields.push({ labelKey: "stage", value: stageId, mono: true });
  }

  if (
    typeof parsed.current === "number" &&
    Number.isFinite(parsed.current) &&
    typeof parsed.limit === "number" &&
    Number.isFinite(parsed.limit)
  ) {
    fields.push({
      labelKey: "budget",
      value: `${parsed.current.toLocaleString()} / ${parsed.limit.toLocaleString()}`,
      mono: true,
    });
  }

  return fields.length > 0 ? { dangerous: false, fields, blocks: [] } : null;
}

/**
 * 要対応項目の `payload_json` からユーザー判断に必要な構造化詳細だけを安全に抽出する。
 *
 * - `secret_input` / `clarification_question` / `agent_task` は常に `null` を返し、内部用 JSON を露出しない。
 * - 破損した JSON や非オブジェクトもフェイルクローズで `null` とし、生文字列を出力しない。
 */
export function extractAttentionDetails(item: AttentionItem): AttentionDetailView | null {
  if (
    !item.payload_json ||
    item.kind === "secret_input" ||
    item.kind === "clarification_question" ||
    item.kind === "agent_task"
  ) {
    return null;
  }

  let raw: unknown;
  try {
    raw = JSON.parse(item.payload_json);
  } catch {
    return null;
  }

  const parsed = asRecord(raw);
  if (!parsed) return null;

  switch (item.kind) {
    case "tool_approval":
      return extractToolApprovalDetails(item, parsed);
    case "lease_conflict":
      return extractLeaseConflictDetails(item, parsed);
    case "stage_or_budget_gate":
      return extractGateDetails(item, parsed);
    default:
      return null;
  }
}
