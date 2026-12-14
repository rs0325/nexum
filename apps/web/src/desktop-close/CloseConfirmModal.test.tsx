import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import CloseConfirmModal from "./CloseConfirmModal";
import {
  executeCloseAction,
  getCloseBehavior,
  isDesktopCloseSupported,
  setCloseBehavior,
  subscribeCloseRequested,
} from "./desktopCloseBridge";

function installBridge(overrides: Partial<NexumCloseBridge> = {}) {
  const bridge: NexumCloseBridge = {
    getBehavior: vi.fn(async () => ({ behavior: "ask" as const })),
    setBehavior: vi.fn(async (behavior: DesktopCloseBehavior) => ({ behavior })),
    executeAction: vi.fn(async () => {}),
    onCloseRequested: vi.fn(() => () => {}),
    ...overrides,
  };
  window.__NEXUM_CLOSE__ = bridge;
  return bridge;
}

afterEach(() => {
  cleanup();
  delete window.__NEXUM_CLOSE__;
});

describe("desktopCloseBridge", () => {
  it("ブリッジのない Web / PWA では安全に何もしない", async () => {
    expect(isDesktopCloseSupported()).toBe(false);
    expect(await getCloseBehavior()).toBeNull();
    expect(await setCloseBehavior("tray")).toBeNull();
    await expect(executeCloseAction("quit_all", true)).resolves.toBeUndefined();
    const unsubscribe = subscribeCloseRequested(() => {});
    expect(() => unsubscribe()).not.toThrow();
  });

  it("デスクトップではブリッジへ委譲し、購読解除関数を返す", async () => {
    const off = vi.fn();
    const bridge = installBridge({ onCloseRequested: vi.fn(() => off) });
    expect(isDesktopCloseSupported()).toBe(true);
    expect(await getCloseBehavior()).toBe("ask");
    expect(await setCloseBehavior("quit_app")).toBe("quit_app");
    expect(bridge.setBehavior).toHaveBeenCalledWith("quit_app");
    await executeCloseAction("tray");
    expect(bridge.executeAction).toHaveBeenCalledWith({ action: "tray", remember: false });
    const callback = vi.fn();
    subscribeCloseRequested(callback)();
    expect(bridge.onCloseRequested).toHaveBeenCalledWith(callback);
    expect(off).toHaveBeenCalled();
  });
});

describe("CloseConfirmModal", () => {
  it("3 択カードと記憶チェックを表示し、選んだ動作を記憶フラグ付きで実行して閉じる", async () => {
    const bridge = installBridge();
    const onClose = vi.fn();
    const { container } = render(<CloseConfirmModal onClose={onClose} />);
    expect(container.ownerDocument.querySelector("[data-close-confirm-modal-root]")).not.toBeNull();
    expect(screen.getByRole("dialog", { name: "ウィンドウを閉じますか？" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "トレイに格納して常駐" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "アプリのみ終了（デーモン継続）" })).toBeTruthy();

    fireEvent.click(screen.getByLabelText("次回からこの選択を記憶する"));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "デーモンを含めて完全終了" }));
    });
    expect(bridge.executeAction).toHaveBeenCalledWith({ action: "quit_all", remember: true });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("キャンセルでは何も実行せず閉じ、実行に失敗したらエラーを出して開いたままにする", async () => {
    const bridge = installBridge({
      executeAction: vi.fn(async () => {
        throw new Error("shell unavailable");
      }),
    });
    const onClose = vi.fn();
    render(<CloseConfirmModal onClose={onClose} />);
    fireEvent.click(screen.getByRole("button", { name: "キャンセル" }));
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(bridge.executeAction).not.toHaveBeenCalled();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "トレイに格納して常駐" }));
    });
    expect(bridge.executeAction).toHaveBeenCalledWith({ action: "tray", remember: false });
    expect(screen.getByRole("alert").textContent).toContain("shell unavailable");
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
