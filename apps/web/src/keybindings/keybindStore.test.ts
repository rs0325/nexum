import { createElement } from "react";
import { act, cleanup, render } from "@testing-library/react";
import brand from "virtual:nexum-brand";
import { afterEach, describe, expect, it } from "vitest";
import { getPromptSettings, resetPromptSettingsForTests } from "../composer/promptSettingsStore";
import {
  KEYBIND_ACTIONS,
  assignKeybindOverridingConflicts,
  comboFromEvent,
  findConflicts,
  formatCombo,
  getKeybinds,
  isValidCombo,
  matchesDragModifier,
  matchesKeybind,
  modifierComboFromEvent,
  reloadKeybindsForTests,
  requiresModifier,
  resetAllKeybinds,
  resetKeybind,
  setKeybind,
  useKeybindStore,
} from "./keybindStore";

const STORAGE_KEY = `${brand.cliName}.keybindings.v1`;
const PROMPT_STORAGE_KEY = `${brand.cliName}.promptSettings.v1`;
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
  window.localStorage.removeItem(PROMPT_STORAGE_KEY);
  resetPromptSettingsForTests();
  reloadKeybindsForTests();
});

describe("カタログ", () => {
  it("設計どおり 24 アクションを重複なく定義し、既定バインドに競合がない", () => {
    expect(KEYBIND_ACTIONS).toHaveLength(24);
    expect(new Set(KEYBIND_ACTIONS.map((a) => a.id)).size).toBe(24);
    for (const action of KEYBIND_ACTIONS) {
      expect(findConflicts(action.id, action.defaultCombo)).toEqual([]);
    }
    expect(getKeybinds()["app.reload"]).toBe("Mod+KeyR");
    expect(getKeybinds()["fileViewer.openExternal"]).toBe("Mod+KeyO");
    expect(getKeybinds()["pane.splitDown"]).toBe("Mod+Shift+Backslash");
  });

  it("composer.submit をエディタカテゴリ先頭に既定 Enter で定義する", () => {
    const editor = KEYBIND_ACTIONS.filter((a) => a.category === "editor");
    expect(editor[0]).toEqual({ id: "composer.submit", category: "editor", scope: "composer", defaultCombo: "Enter" });
    expect(getKeybinds()["composer.submit"]).toBe("Enter");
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

  it("allowEnterCombos 指定時は NumpadEnter を Enter へ正規化し、修飾キー＋Enter を受理する", () => {
    const enter = { allowEnterCombos: true };
    expect(comboFromEvent(key("Enter"), "other", enter)).toBe("Enter");
    expect(comboFromEvent(key("NumpadEnter", { key: "Enter" }), "other", enter)).toBe("Enter");
    expect(comboFromEvent(key("NumpadEnter", { key: "Enter" }), "other")).toBe("NumpadEnter");
    expect(comboFromEvent(key("Enter", { shiftKey: true }), "other", enter)).toBe("Shift+Enter");
    expect(comboFromEvent(key("Enter", { altKey: true }), "other", enter)).toBe("Alt+Enter");
    expect(comboFromEvent(key("Enter", { ctrlKey: true }), "other", enter)).toBe("Mod+Enter");
    expect(comboFromEvent(key("Enter", { metaKey: true }), "mac", enter)).toBe("Mod+Enter");
    expect(comboFromEvent(key("Enter", { ctrlKey: true }), "mac", enter)).toBe("Ctrl+Enter");
    expect(comboFromEvent(key("Enter", { ctrlKey: true, shiftKey: true }), "other", enter)).toBe("Mod+Shift+Enter");
    expect(comboFromEvent(key("Enter", { ctrlKey: true, altKey: true }), "other", enter)).toBe("Mod+Alt+Enter");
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

  it("composer.submit は Enter 単体・修飾キー＋Enter・修飾付きショートカットを許可し、通常単キーは拒否する", () => {
    for (const combo of ["Enter", "Shift+Enter", "Alt+Enter", "Mod+Enter", "Ctrl+Enter", "Mod+Shift+Enter", "Mod+KeyS"]) {
      expect(requiresModifier("composer.submit", combo)).toBe(false);
    }
    for (const combo of ["KeyA", "Space", "Backspace", "Shift+KeyA"]) {
      expect(requiresModifier("composer.submit", combo)).toBe(true);
    }
    expect(requiresModifier("composer.toggleMarkdown", "Enter")).toBe(true);
  });
});

describe("findConflicts", () => {
  it("重なるスコープの重複だけを検出する", () => {
    expect(findConflicts("modal.usage", "Mod+KeyB")).toEqual(["pane.toggleLeft"]);
    expect(findConflicts("view.sessions", "KeyY")).toEqual(["attention.approve"]);
    expect(findConflicts("composer.toggleMarkdown", "Mod+KeyO")).toEqual([]);
    expect(findConflicts("fileViewer.openExternal", "Mod+KeyB")).toEqual([]);
    expect(findConflicts("composer.submit", "Mod+Shift+KeyM")).toEqual(["composer.toggleMarkdown"]);
    expect(findConflicts("composer.submit", "Mod+KeyR")).toEqual(["app.reload"]);
    expect(findConflicts("composer.submit", "Mod+KeyO")).toEqual([]);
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

describe("旧プロンプト設定からの移行", () => {
  function loadWith(prompt: unknown, keybinds?: unknown) {
    window.localStorage.setItem(PROMPT_STORAGE_KEY, JSON.stringify(prompt));
    if (keybinds !== undefined) window.localStorage.setItem(STORAGE_KEY, JSON.stringify(keybinds));
    resetPromptSettingsForTests();
    reloadKeybindsForTests();
  }

  it("sendKeybind が mod_enter なら composer.submit を Mod+Enter で初期化する", () => {
    loadWith({ sendKeybind: "mod_enter" });
    expect(getKeybinds()["composer.submit"]).toBe("Mod+Enter");
  });

  it("sendKeybind が enter または未保存なら既定 Enter を使う", () => {
    loadWith({ sendKeybind: "enter" });
    expect(getKeybinds()["composer.submit"]).toBe("Enter");
    window.localStorage.removeItem(PROMPT_STORAGE_KEY);
    resetPromptSettingsForTests();
    reloadKeybindsForTests();
    expect(getKeybinds()["composer.submit"]).toBe("Enter");
  });

  it("composer.submit が明示保存済みならそちらを優先する", () => {
    loadWith({ sendKeybind: "mod_enter" }, { "composer.submit": "Shift+Enter" });
    expect(getKeybinds()["composer.submit"]).toBe("Shift+Enter");
  });

  it("移行後に既定へ戻すと旧設定も更新され、再読込で再移行しない", () => {
    loadWith({ sendKeybind: "mod_enter" });
    resetKeybind("composer.submit");
    expect(getPromptSettings().sendKeybind).toBe("enter");
    resetPromptSettingsForTests();
    reloadKeybindsForTests();
    expect(getKeybinds()["composer.submit"]).toBe("Enter");

    setKeybind("composer.submit", "Mod+Enter");
    expect(getPromptSettings().sendKeybind).toBe("mod_enter");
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

  it("composer.submit は Enter / NumpadEnter と設定した修飾キー＋Enter だけに一致する", () => {
    expect(matchesKeybind(key("Enter"), "composer.submit", "other")).toBe(true);
    expect(matchesKeybind(key("NumpadEnter", { key: "Enter" }), "composer.submit", "other")).toBe(true);
    expect(matchesKeybind(key("Enter", { shiftKey: true }), "composer.submit", "other")).toBe(false);
    expect(matchesKeybind(key("Enter", { isComposing: true }), "composer.submit", "other")).toBe(false);

    for (const [combo, init] of [
      ["Shift+Enter", { shiftKey: true }],
      ["Alt+Enter", { altKey: true }],
      ["Mod+Enter", { ctrlKey: true }],
    ] as const) {
      setKeybind("composer.submit", combo);
      expect(matchesKeybind(key("Enter", init), "composer.submit", "other")).toBe(true);
      expect(matchesKeybind(key("NumpadEnter", { key: "Enter", ...init }), "composer.submit", "other")).toBe(true);
      expect(matchesKeybind(key("Enter"), "composer.submit", "other")).toBe(false);
    }
    setKeybind("composer.submit", "Mod+Enter");
    expect(matchesKeybind(key("Enter", { metaKey: true }), "composer.submit", "mac")).toBe(true);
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

describe("canvas.dragConnected（修飾キー単体コンボ）", () => {
  const up = (key: string, init: KeyboardEventInit = {}) => new KeyboardEvent("keyup", { key, ...init });
  const pointer = (init: Partial<Record<"ctrlKey" | "metaKey" | "altKey" | "shiftKey", boolean>> = {}) => ({
    ctrlKey: false,
    metaKey: false,
    altKey: false,
    shiftKey: false,
    ...init,
  });

  it("canvas スコープ・既定 Ctrl で定義し、他スコープの同じコンボと競合扱いしない", () => {
    expect(KEYBIND_ACTIONS.find((a) => a.id === "canvas.dragConnected")).toEqual({
      id: "canvas.dragConnected",
      category: "navigation",
      scope: "canvas",
      defaultCombo: "Ctrl",
    });
    expect(getKeybinds()["canvas.dragConnected"]).toBe("Ctrl");
    expect(findConflicts("canvas.dragConnected", "Mod+KeyB")).toEqual([]);
    expect(findConflicts("pane.toggleLeft", "Mod+KeyB", { ...getKeybinds(), "canvas.dragConnected": "Mod+KeyB" })).toEqual(
      [],
    );
    expect(requiresModifier("canvas.dragConnected", "Ctrl")).toBe(false);
  });

  it("isValidCombo は修飾キーのみの組み合わせを canvas スコープだけで受け入れる", () => {
    for (const combo of ["Ctrl", "Alt", "Shift", "Meta", "Mod", "Ctrl+Shift", "Alt+Shift", "Mod+KeyG"]) {
      expect(isValidCombo(combo, "canvas")).toBe(true);
    }
    expect(isValidCombo("Ctrl", "global")).toBe(false);
    expect(isValidCombo("Alt+Shift", "nonInput")).toBe(false);
    expect(isValidCombo("Mod+KeyG", "global")).toBe(true);
    expect(isValidCombo("Ctrl+", "canvas")).toBe(false);
    expect(isValidCombo("KeyA", "canvas")).toBe(false);
    expect(isValidCombo("invalid", "canvas")).toBe(false);
    expect(isValidCombo("Ctrl+Ctrl", "canvas")).toBe(false);
    expect(requiresModifier("canvas.dragConnected", "KeyY")).toBe(true);
  });

  it("保存済みの修飾キー単体コンボは canvas アクションだけ復元する", () => {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify({ "canvas.dragConnected": "Alt+Shift", "app.reload": "Ctrl" }));
    reloadKeybindsForTests();
    expect(getKeybinds()["canvas.dragConnected"]).toBe("Alt+Shift");
    expect(getKeybinds()["app.reload"]).toBe("Mod+KeyR");
  });

  it("formatCombo は修飾キー単体・組み合わせもラベル化する", () => {
    expect(formatCombo("Ctrl", "other")).toBe("Ctrl");
    expect(formatCombo("Mod", "other")).toBe("Ctrl");
    expect(formatCombo("Meta", "other")).toBe("Win");
    expect(formatCombo("Alt+Shift", "other")).toBe("Alt+Shift");
    expect(formatCombo("Mod", "mac")).toBe("⌘");
    expect(formatCombo("Ctrl+Shift", "mac")).toBe("⌃⇧");
  });

  it("modifierComboFromEvent は離した修飾キーと押下中の修飾キーを正規順で返し、通常キーは null", () => {
    expect(modifierComboFromEvent(up("Control"))).toBe("Ctrl");
    expect(modifierComboFromEvent(up("Shift", { ctrlKey: true }))).toBe("Ctrl+Shift");
    expect(modifierComboFromEvent(up("Alt", { shiftKey: true, metaKey: true }))).toBe("Meta+Alt+Shift");
    expect(modifierComboFromEvent(up("g", { ctrlKey: true }))).toBeNull();
  });

  it("matchesDragModifier は修飾キー・Mod のプラットフォーム解決・物理キー押下を判定する", () => {
    expect(matchesDragModifier("Ctrl", pointer({ ctrlKey: true }))).toBe(true);
    expect(matchesDragModifier("Ctrl", pointer({ metaKey: true }))).toBe(false);
    expect(matchesDragModifier("Mod", pointer({ metaKey: true }), undefined, "mac")).toBe(true);
    expect(matchesDragModifier("Mod", pointer({ ctrlKey: true }), undefined, "mac")).toBe(false);
    expect(matchesDragModifier("Mod", pointer({ ctrlKey: true }), undefined, "other")).toBe(true);
    expect(matchesDragModifier("Alt", pointer({ altKey: true }))).toBe(true);
    expect(matchesDragModifier("Shift", pointer({ shiftKey: true }))).toBe(true);
    expect(matchesDragModifier("Meta", pointer({ metaKey: true }))).toBe(true);
    expect(matchesDragModifier("Alt+Shift", pointer({ altKey: true }))).toBe(false);
    expect(matchesDragModifier("Alt+Shift", pointer({ altKey: true, shiftKey: true }))).toBe(true);
    expect(matchesDragModifier("Ctrl+KeyG", pointer({ ctrlKey: true }))).toBe(false);
    expect(matchesDragModifier("Ctrl+KeyG", pointer({ ctrlKey: true }), new Set(["KeyG"]))).toBe(true);
    expect(matchesDragModifier("KeyG", pointer(), new Set(["KeyG"]))).toBe(true);
    expect(matchesDragModifier(null, pointer({ ctrlKey: true }))).toBe(false);
  });
});
