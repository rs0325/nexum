import type { AttentionItem, SessionSummary } from "@nexum/rpc-types";
import type { SessionTimeline } from "../core-store";

/** 5 状態カラーに `stopped` を加えたセッション表示状態。 */
export type SessionTone = "idle" | "running" | "attention" | "lease-wait" | "error" | "stopped";

/**
 * ターン進行をブロックしてユーザー応答を待っている未処理要対応か判定する。
 * 非ブロッキング起票（`agent_task` かつ `{"non_blocking": true}`）は回答待ち状態にしない。
 */
export function isBlockingPendingAttention(item: AttentionItem): boolean {
  if (item.status !== "pending") return false;
  if (item.kind !== "agent_task") return true;
  if (!item.payload_json) return true;
  try {
    const parsed: unknown = JSON.parse(item.payload_json);
    if (
      parsed &&
      typeof parsed === "object" &&
      !Array.isArray(parsed) &&
      (parsed as Record<string, unknown>).non_blocking === true
    ) {
      return false;
    }
  } catch {
    // 解釈不能な場合は安全側（ブロッキング扱い）に倒す。
  }
  return true;
}

/**
 * 実行中ターンに未解決の要対応・リース待ちがあればそれを優先して表示状態を決める。
 * `hasPendingAttention` が明示された場合はライブの未処理要対応有無を正本とし、
 * タイムライン未読込でも即座に `attention` を反映し、回答後は同一ターン内でも `running` へ戻す。
 * ターンを終えて回答を待つドライバーもあるため、`idle` でも未処理要対応があれば `attention` とする。
 */
export function sessionTone(
  session: SessionSummary,
  timeline?: SessionTimeline,
  hasPendingAttention?: boolean,
): SessionTone {
  if (session.status === "idle" && hasPendingAttention) return "attention";
  if (session.status !== "running") return session.status;
  const items = timeline?.items ?? [];
  let turn;
  for (let i = items.length - 1; i >= 0 && !turn; i--) {
    const item = items[i];
    if (item.type === "turn") turn = timeline?.turns[item.turnId];
  }
  if (turn?.running && turn.leases.length > 0) return "lease-wait";
  if (hasPendingAttention !== undefined) {
    return hasPendingAttention ? "attention" : "running";
  }
  if (turn?.running && turn.attention.length > 0) return "attention";
  return "running";
}
