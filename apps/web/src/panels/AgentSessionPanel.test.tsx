import type { SessionSummary } from "@nexum/rpc-types";
import { cleanup, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { AgentSessionPanel } from "./AgentSessionPanel";
import { mountPanel } from "./remoteTestSupport";

function session(id: string, driverId: string): SessionSummary {
  return {
    session_id: id,
    workspace_id: "w1",
    driver_id: driverId,
    title: `Chat ${id}`,
    status: "idle",
    target: { kind: "local", working_dir: "/w" },
    sort_order: 0,
    project_sort_order: 0,
    created_at_ms: 1,
    updated_at_ms: 1,
  };
}

async function mount(driverId: string) {
  await mountPanel(
    {
      "session.list": () => ({ sessions: [session("s1", driverId)] }),
      "session.events": () => ({ events: [], has_more: false }),
    },
    <AgentSessionPanel sessionId="s1" onTitle={() => {}} />,
  );
  return screen.getByRole("textbox", { name: "プロンプト" }) as HTMLTextAreaElement;
}

describe("AgentSessionPanel", () => {
  afterEach(cleanup);

  it("閲覧専用アーカイブ（import:*）として引き継いだセッションは案内を表示して送信欄を無効にする", async () => {
    const prompt = await mount("import:cursor");
    expect(screen.getByRole("note").textContent).toContain("閲覧専用で引き継がれました");
    expect(prompt.disabled).toBe(true);
  });

  it.each(["claude-cli", "acp:codex"])("実行ドライバー %s へ引き継いだセッションは案内なしで送信できる", async (driverId) => {
    const prompt = await mount(driverId);
    expect(screen.queryByRole("note")).toBeNull();
    expect(prompt.disabled).toBe(false);
  });
});
