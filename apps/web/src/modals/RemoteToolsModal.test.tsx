import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import RemoteToolsModal from "./RemoteToolsModal";

vi.mock("../panels/LeaseMonitorPanel", () => ({
  default: ({ workspaceId }: { workspaceId: string }) => <p>lease:{workspaceId}</p>,
}));
vi.mock("../panels/SftpExplorerPanel", () => ({
  default: ({ workspaceId }: { workspaceId: string }) => <p>sftp:{workspaceId}</p>,
}));
vi.mock("../panels/DbInspectorPanel", () => ({
  default: ({ workspaceId, onOpenInbox }: { workspaceId: string; onOpenInbox: (id: string) => void }) => (
    <button type="button" onClick={() => onOpenInbox("att-1")}>
      db:{workspaceId}
    </button>
  ),
}));

function renderModal(initialTab?: "leases" | "sftp" | "db") {
  const onClose = vi.fn();
  const onOpenInbox = vi.fn();
  render(<RemoteToolsModal workspaceId="w1" initialTab={initialTab} onClose={onClose} onOpenInbox={onOpenInbox} />);
  return { onClose, onOpenInbox };
}

const tab = (name: string) => screen.getByRole("tab", { name });

describe("RemoteToolsModal", () => {
  afterEach(cleanup);

  it("既定ではリース監視タブを選び、パネルを遅延読み込みして表示する", async () => {
    renderModal();
    const dialog = screen.getByRole("dialog", { name: "リモートツール" });
    expect(dialog.getAttribute("data-remote-tools-modal-root")).toBe("true");
    expect(tab("リース監視").getAttribute("aria-selected")).toBe("true");
    expect(await screen.findByText("lease:w1")).toBeTruthy();
  });

  it("指定タブを初期選択し、縦タブのクリックと矢印キーで単一ペインを切り替える", async () => {
    const { onOpenInbox } = renderModal("sftp");
    expect(tab("SFTP").getAttribute("aria-selected")).toBe("true");
    expect(await screen.findByText("sftp:w1")).toBeTruthy();

    fireEvent.click(tab("DB インスペクタ"));
    fireEvent.click(await screen.findByText("db:w1"));
    expect(onOpenInbox).toHaveBeenCalledWith("att-1");
    expect(screen.queryByText("sftp:w1")).toBeNull();

    fireEvent.keyDown(tab("DB インスペクタ"), { key: "ArrowDown" });
    expect(tab("リース監視").getAttribute("aria-selected")).toBe("true");
    expect(document.activeElement).toBe(tab("リース監視"));
    fireEvent.keyDown(tab("リース監視"), { key: "ArrowUp" });
    expect(tab("DB インスペクタ").getAttribute("aria-selected")).toBe("true");
    fireEvent.keyDown(tab("DB インスペクタ"), { key: "Home" });
    expect(await screen.findByText("lease:w1")).toBeTruthy();
  });

  it("閉じるボタン・Escape・背景クリックで閉じ、IME 変換中の Escape では閉じない", () => {
    const { onClose } = renderModal();
    fireEvent.keyDown(window, { key: "Escape", isComposing: true });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.click(screen.getByRole("button", { name: "閉じる" }));
    fireEvent.mouseDown(screen.getByRole("dialog"));
    expect(onClose).toHaveBeenCalledTimes(2);
    fireEvent.mouseDown(document.querySelector(".nx-rtm-backdrop")!);
    expect(onClose).toHaveBeenCalledTimes(3);
  });
});
