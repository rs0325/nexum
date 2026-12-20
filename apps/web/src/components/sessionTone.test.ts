import type { SessionStatus, SessionSummary } from "@nexum/rpc-types";
import { describe, expect, it } from "vitest";
import { applyAgentEvent, emptyTimeline } from "../core-store";
import { sessionTone } from "./sessionTone";

const session = (status: SessionStatus): SessionSummary => ({
  session_id: "s1",
  workspace_id: "w1",
  driver_id: "mock",
  title: "Session 1",
  status,
  target: { kind: "local", working_dir: "/w" },
  sort_order: 0,
  project_sort_order: 0,
  created_at_ms: 1,
  updated_at_ms: 1,
});

describe("sessionTone", () => {
  it.each([
    ["running", true, "attention"],
    ["running", false, "running"],
    ["idle", true, "attention"],
    ["idle", false, "idle"],
    ["error", true, "error"],
    ["stopped", true, "stopped"],
  ] as const)("状態 %s・未処理要対応 %s は %s と表示する", (status, hasPendingAttention, tone) => {
    expect(sessionTone(session(status), undefined, hasPendingAttention)).toBe(tone);
  });

  it("実行中のリース待ちは未処理要対応より優先する", () => {
    let timeline = applyAgentEvent(emptyTimeline(), 1, { kind: "turn_started", turn_id: "t1" });
    timeline = applyAgentEvent(timeline, 2, { kind: "lease_required", turn_id: "t1", target_id: "srv", os_user: "dev", scope: "exec" });
    expect(sessionTone(session("running"), timeline, true)).toBe("lease-wait");
  });
});
