import { createElement } from "react";
import { act, cleanup, render } from "@testing-library/react";
import brand from "virtual:nexum-brand";
import { afterEach, describe, expect, it } from "vitest";
import {
  KEYBIND_ACTIONS,
  assignKeybindOverridingConflicts,
  comboFromEvent,
  findConflicts,
  formatCombo,
  getKeybinds,
  matchesKeybind,
  reloadKeybindsForTests,
  requiresModifier,
  resetAllKeybinds,
  resetKeybind,
  setKeybind,
  useKeybindStore,
} from "./keybindStore";

const STORAGE_KEY = `${brand.cliName}.keybindings.v1`;
const originalLocalStorageDescriptor = Object.getOwnPropertyDescriptor(window, "localStorage");

function key(code: string, init: Partial<KeyboardEventInit> & { keyCode?: number } = {}) {
  const event = new KeyboardEvent("keydown", { code, key: init.key ?? code, ...init });
  if (init.keyCode !== undefined) Object.defineProperty(event, "keyCode", { value: init.keyCode });
  return event;
}

afterEach(() => {
  cleanup();
  if (originalLocalStorageDescriptor) Object.defineProperty(window, "localStorage", originalLocalStorageDescriptor);
  window.localStorage.removeItem(STORAGE_KEY);
  reloadKeybindsForTests();
});

describe("カタログ", () => {
  it("設計どおり 22 アクションを重複なく定義し、既定バインドに競合がない", () => {
    expect(KEYBIND_ACTIONS).toHaveLength(22);
    expect(new Set(KEYBIND_ACTIONS.map((a) => a.id)).size).toBe(22);
    for (const action of KEYBIND_ACTIONS) {
      expect(findConflicts(action.id, action.defaultCombo)).toEqual([]);
    }
    expect(getKeybinds()["app.reload"]).toBe("Mod+KeyR");
    expect(getKeybinds()["fileViewer.openExternal"]).toBe("Mod+KeyO");
    expect(getKeybinds()["pane.splitDown"]).toBe("Mod+Shift+Backslash");
  });
});

describe("comboFromEvent", () => {
  it("Win/Linux では Ctrl を Mod、macOS では ⌘ を Mod として物理キーで正規化する", () => {
    expect(comboFromEvent(key("Backslash", { ctrlKey: true, shiftKey: true, key: "|" }), "other")).toBe(
      "Mod+Shift+Backslash",
    );
    expect(comboFromEvent(key("KeyB", { metaKey: true, altKey: true, key: "∫" }), "mac")).toBe("Mod+Alt+KeyB");
    expect(comboFromEvent(key("KeyB", { ctrlKey: true }), "mac")).toBe("Ctrl+KeyB");
    expect(comboFromEvent(key("KeyB", { metaKey: true }), "other")).toBe("Meta+KeyB");
  });

  it("修飾キー単体と IME 変換中は確定しない", () => {
    expect(comboFromEvent(key("ControlLeft", { key: "Control", ctrlKey: true }), "other")).toBeNull();
    expect(comboFromEvent(key("ShiftRight", { key: "Shift", shiftKey: true }), "other")).toBeNull();
    expect(comboFromEvent(key("KeyA", { isComposing: true }), "other")).toBeNull();
    expect(comboFromEvent(key("KeyA", { key: "Process", keyCode: 229 }), "other")).toBeNull();
  });
});

describe("formatCombo", () => {
  it("プラットフォーム別の表記に整形する", () => {
    expect(formatCombo("Mod+Shift+Backslash", "other")).toBe("Ctrl+Shift+\\");
    expect(formatCombo("Mod+Shift+Backslash", "mac")).toBe("⌘⇧\\");
    expect(formatCombo("Mod+Alt+KeyB", "mac")).toBe("⌘⌥B");
    expect(formatCombo("Alt+Digit1", "other")).toBe("Alt+1");
    expect(formatCombo("Mod+Comma", "other")).toBe("Ctrl+,");
    expect(formatCombo("KeyY", "other")).toBe("Y");
  });
});

describe("requiresModifier", () => {
  it("グローバル操作の単一文字キーは拒否し、F キーや修飾付き、非入力スコープは許可する", () => {
    expect(requiresModifier("modal.settings", "KeyS")).toBe(true);
    expect(requiresModifier("modal.settings", "Shift+KeyS")).toBe(true);
    expect(requiresModifier("modal.settings", "F2")).toBe(false);
    expect(requiresModifier("modal.settings", "Alt+KeyS")).toBe(false);
    expect(requiresModifier("attention.approve", "KeyA")).toBe(false);
  });
});

describe("findConflicts", () => {
  it("重なるスコープの重複だけを検出する", () => {
    expect(findConflicts("modal.usage", "Mod+KeyB")).toEqual(["pane.toggleLeft"]);
    expect(findConflicts("view.sessions", "KeyY")).toEqual(["attention.approve"]);
    expect(findConflicts("composer.toggleMarkdown", "Mod+KeyO")).toEqual([]);
    expect(findConflicts("fileViewer.openExternal", "Mod+KeyB")).toEqual([]);
  });
});

describe("永続化とリセット", () => {
  it("既定値との差分だけを保存し、個別・全体リセットで既定へ戻す", () => {
    setKeybind("app.reload", "Mod+Shift+KeyX");
    setKeybind("attention.deny", null);
    expect(JSON.parse(window.localStorage.getItem(STORAGE_KEY) ?? "{}")).toEqual({
      "app.reload": "Mod+Shift+KeyX",
      "attention.deny": null,
    });

    reloadKeybindsForTests();
    expect(getKeybinds()["app.reload"]).toBe("Mod+Shift+KeyX");
    expect(getKeybinds()["attention.deny"]).toBeNull();

    resetKeybind("app.reload");
    expect(getKeybinds()["app.reload"]).toBe("Mod+KeyR");
    resetAllKeybinds();
    expect(getKeybinds()["attention.deny"]).toBe("KeyN");
    expect(window.localStorage.getItem(STORAGE_KEY)).toBeNull();
  });

  it("競合先を解除して上書きできる", () => {
    assignKeybindOverridingConflicts("modal.usage", "Mod+KeyB");
    expect(getKeybinds()["modal.usage"]).toBe("Mod+KeyB");
    expect(getKeybinds()["pane.toggleLeft"]).toBeNull();
  });

  it("破損データ・未知アクション・不正な値は無視して既定値を使う", () => {
    window.localStorage.setItem(STORAGE_KEY, "{broken");
    reloadKeybindsForTests();
    expect(getKeybinds()["app.reload"]).toBe("Mod+KeyR");

    window.localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({ "app.reload": "<script>", unknown: "KeyA", "modal.usage": "Alt+KeyU" }),
    );
    reloadKeybindsForTests();
    expect(getKeybinds()["app.reload"]).toBe("Mod+KeyR");
    expect(getKeybinds()["modal.usage"]).toBe("Alt+KeyU");
    expect("unknown" in getKeybinds()).toBe(false);
  });

  it("localStorage が SecurityError を送出してもインメモリで動作する", () => {
    Object.defineProperty(window, "localStorage", {
      configurable: true,
      get() {
        throw new DOMException("The operation is insecure.", "SecurityError");
      },
    });
    expect(() => reloadKeybindsForTests()).not.toThrow();
    expect(() => setKeybind("app.reload", "F5")).not.toThrow();
    expect(getKeybinds()["app.reload"]).toBe("F5");
  });
});

describe("matchesKeybind / useKeybindStore", () => {
  it("現在のバインドと一致する押下だけを判定し、未割当や IME 中は一致しない", () => {
    expect(matchesKeybind(key("KeyR", { ctrlKey: true }), "app.reload", "other")).toBe(true);
    expect(matchesKeybind(key("KeyR", { ctrlKey: true, shiftKey: true }), "app.reload", "other")).toBe(false);
    expect(matchesKeybind(key("KeyR", { metaKey: true }), "app.reload", "mac")).toBe(true);
    expect(matchesKeybind(key("KeyY", { isComposing: true }), "attention.approve", "other")).toBe(false);
    setKeybind("app.reload", null);
    expect(matchesKeybind(key("KeyR", { ctrlKey: true }), "app.reload", "other")).toBe(false);
  });

  it("フックは変更を購読して再描画する", () => {
    const seen: (string | null)[] = [];
    function Probe() {
      seen.push(useKeybindStore()["modal.github"]);
      return null;
    }
    render(createElement(Probe));
    act(() => setKeybind("modal.github", "Alt+KeyG"));
    expect(seen.at(-1)).toBe("Alt+KeyG");
  });
});
