import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import HarnessSettingsModalDefault, { HarnessSettingsModal } from "./HarnessSettingsModal";

const studio = vi.hoisted(() => ({ dirty: false }));

vi.mock("../views/HarnessStudioView", () => ({
  default: ({ workspaceId }: { workspaceId: string }) => (
    <div className="harness-studio" data-testid="studio">
      <header className="hs-main-header">
        <span>{workspaceId}</span>
        {studio.dirty && (
          <span className="tag" data-tone="attention">
            未保存
          </span>
        )}
      </header>
    </div>
  ),
}));

afterEach(() => {
  cleanup();
  studio.dirty = false;
  vi.restoreAllMocks();
});

describe("HarnessSettingsModal", () => {
  it("「ハーネス設定」タイトルで HarnessStudioView を遅延読み込みし、未保存変更が無ければそのまま閉じる", async () => {
    expect(HarnessSettingsModalDefault).toBe(HarnessSettingsModal);
    const onClose = vi.fn();
    const confirm = vi.spyOn(window, "confirm");
    render(<HarnessSettingsModal workspaceId="ws1" onClose={onClose} />);
    expect(screen.getByRole("dialog", { name: "ハーネス設定" })).toBeTruthy();
    expect((await screen.findByTestId("studio")).textContent).toContain("ws1");

    fireEvent.keyDown(window, { key: "Escape" });
    expect(confirm).not.toHaveBeenCalled();
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("未保存変更があるときは破棄確認を出し、拒否なら閉じず承認なら閉じる", async () => {
    studio.dirty = true;
    const onClose = vi.fn();
    const confirm = vi.spyOn(window, "confirm").mockReturnValueOnce(false).mockReturnValueOnce(true);
    render(<HarnessSettingsModal workspaceId="ws1" onClose={onClose} />);
    await screen.findByTestId("studio");

    fireEvent.click(screen.getByRole("button", { name: "閉じる" }));
    expect(confirm).toHaveBeenCalledWith("未保存の変更があります。破棄して閉じますか？");
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("ワークスペース未選択時は案内を表示しスタジオを読み込まない", () => {
    render(<HarnessSettingsModal workspaceId={null} onClose={vi.fn()} />);
    expect(screen.getByText("ワークスペースを追加してください")).toBeTruthy();
    expect(screen.queryByTestId("studio")).toBeNull();
  });
});
