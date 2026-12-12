import type { SessionSummary } from "@nexum/rpc-types";
import type { SessionTimeline } from "../core-store";

/** 5 状態カラーに `stopped` を加えたセッション表示状態。 */
export type SessionTone = "idle" | "running" | "attention" | "lease-wait" | "error" | "stopped";

/** 実行中ターンに未解決の要対応・リース待ちがあればそれを優先して表示状態を決める。 */
export function sessionTone(session: SessionSummary, timeline?: SessionTimeline): SessionTone {
  if (session.status !== "running") return session.status;
  const items = timeline?.items ?? [];
  let turn;
  for (let i = items.length - 1; i >= 0 && !turn; i--) {
    const item = items[i];
    if (item.type === "turn") turn = timeline?.turns[item.turnId];
  }
  if (turn?.running && turn.leases.length > 0) return "lease-wait";
  if (turn?.running && turn.attention.length > 0) return "attention";
  return "running";
}
