import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import brand from "virtual:nexum-brand";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../i18n";
import KeybindingsSettingsPanel from "./KeybindingsSettingsPanel";
import { getKeybinds, reloadKeybindsForTests, setKeybind } from "./keybindStore";

const STORAGE_KEY = `${brand.cliName}.keybindings.v1`;

function row(actionId: string): HTMLElement {
  return document.querySelector(`[data-action-id="${actionId}"]`) as HTMLElement;
}

function recordButton(actionId: string): HTMLElement {
  return row(actionId).querySelector(".kb-record") as HTMLElement;
}

function press(code: string, init: KeyboardEventInit = {}) {
  act(() => {
    fireEvent.keyDown(window, { code, key: init.key ?? code, ...init });
  });
}

beforeEach(async () => {
  await i18n.changeLanguage("ja");
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  window.localStorage.removeItem(STORAGE_KEY);
  reloadKeybindsForTests();
});

describe("KeybindingsSettingsPanel", () => {
  it("遅延チャンク検証用のルート属性を持ち、カテゴリ別に全アクションを表示する", () => {
    const { container } = render(<KeybindingsSettingsPanel platform="other" />);
    expect(container.querySelector('[data-keybindings-panel-root="true"]')).not.toBeNull();
    expect(container.querySelectorAll(".kb-category")).toHaveLength(6);
    expect(container.querySelectorAll(".kb-row")).toHaveLength(22);
    expect(screen.getByRole("heading", { name: "モーダル" })).toBeTruthy();
    expect(within(row("pane.splitDown")).getByText("Ctrl+Shift+\\")).toBeTruthy();
  });

  it("macOS では ⌘ / ⌥ 表記で表示する", () => {
    render(<KeybindingsSettingsPanel platform="mac" />);
    expect(within(row("pane.toggleRight")).getByText("⌘⌥B")).toBeTruthy();
  });

  it("操作名・キー表記で絞り込み、該当なしを表示する", () => {
    render(<KeybindingsSettingsPanel platform="other" />);
    const search = screen.getByRole("searchbox");
    fireEvent.change(search, { target: { value: "github" } });
    expect(document.querySelectorAll(".kb-row")).toHaveLength(1);
    fireEvent.change(search, { target: { value: "ctrl+r" } });
    expect([...document.querySelectorAll(".kb-row")].map((el) => el.getAttribute("data-action-id"))).toEqual([
      "app.reload",
    ]);
    fireEvent.change(search, { target: { value: "存在しない操作" } });
    expect(screen.getByText("一致するショートカットはありません。")).toBeTruthy();
  });

  it("録音中に押したキーを割り当て、修飾キー単体や IME 変換中は待機する", () => {
    render(<KeybindingsSettingsPanel platform="other" />);
    fireEvent.click(recordButton("modal.github"));
    expect(recordButton("modal.github").getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByRole("status").textContent).toContain("Esc でキャンセル");

    press("ControlLeft", { key: "Control", ctrlKey: true });
    press("KeyQ", { isComposing: true });
    expect(recordButton("modal.github").getAttribute("aria-pressed")).toBe("true");

    press("KeyG", { ctrlKey: true, altKey: true });
    expect(getKeybinds()["modal.github"]).toBe("Mod+Alt+KeyG");
    expect(within(row("modal.github")).getByText("Ctrl+Alt+G")).toBeTruthy();
    expect(recordButton("modal.github").getAttribute("aria-pressed")).toBe("false");
  });

  it("Escape で録音をキャンセルし、Backspace で解除する", () => {
    render(<KeybindingsSettingsPanel platform="other" />);
    fireEvent.click(recordButton("app.reload"));
    press("Escape");
    expect(getKeybinds()["app.reload"]).toBe("Mod+KeyR");

    fireEvent.click(recordButton("app.reload"));
    press("Backspace");
    expect(getKeybinds()["app.reload"]).toBeNull();
    expect(within(row("app.reload")).getByText("未割当")).toBeTruthy();
  });

  it("グローバル操作に修飾キーなしの文字キーを押すと警告して割り当てない", () => {
    render(<KeybindingsSettingsPanel platform="other" />);
    fireEvent.click(recordButton("modal.settings"));
    press("KeyS");
    expect(getKeybinds()["modal.settings"]).toBe("Mod+Comma");
    expect(within(row("modal.settings")).getByRole("alert").textContent).toContain("修飾キー");
  });

  it("競合時は警告し、上書きで競合先を解除、キャンセルで変更しない", () => {
    render(<KeybindingsSettingsPanel platform="other" />);
    fireEvent.click(recordButton("modal.usage"));
    press("KeyB", { ctrlKey: true });
    const banner = document.querySelector(".kb-conflict") as HTMLElement;
    expect(banner.textContent).toContain("「Ctrl+B」は「左サイドバーの開閉」と重複しています。");
    fireEvent.click(within(banner).getByRole("button", { name: "キャンセル" }));
    expect(getKeybinds()["modal.usage"]).toBe("Mod+Shift+KeyU");
    expect(document.querySelector(".kb-conflict")).toBeNull();

    fireEvent.click(recordButton("modal.usage"));
    press("KeyB", { ctrlKey: true });
    fireEvent.click(screen.getByRole("button", { name: "競合先を解除して上書き" }));
    expect(getKeybinds()["modal.usage"]).toBe("Mod+KeyB");
    expect(getKeybinds()["pane.toggleLeft"]).toBeNull();
  });

  it("解除・個別リセット・確認付きの一括リセットができる", () => {
    render(<KeybindingsSettingsPanel platform="other" />);
    const reset = within(row("app.reload")).getByRole("button", { name: "既定に戻す" }) as HTMLButtonElement;
    expect(reset.disabled).toBe(true);

    fireEvent.click(within(row("app.reload")).getByRole("button", { name: "解除" }));
    expect(getKeybinds()["app.reload"]).toBeNull();
    expect(reset.disabled).toBe(false);
    fireEvent.click(reset);
    expect(getKeybinds()["app.reload"]).toBe("Mod+KeyR");

    act(() => setKeybind("view.inbox", "Alt+Digit9"));
    const confirm = vi.spyOn(window, "confirm").mockReturnValueOnce(false).mockReturnValueOnce(true);
    fireEvent.click(screen.getByRole("button", { name: "すべて既定に戻す" }));
    expect(getKeybinds()["view.inbox"]).toBe("Alt+Digit9");
    fireEvent.click(screen.getByRole("button", { name: "すべて既定に戻す" }));
    expect(confirm).toHaveBeenCalledWith("すべてのキーバインドを既定値に戻しますか？");
    expect(getKeybinds()["view.inbox"]).toBe("Alt+Digit3");
  });
});
