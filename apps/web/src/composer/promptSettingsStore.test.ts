import { createElement } from "react";
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import brand from "virtual:nexum-brand";
import {
  getPromptSettings,
  type PromptSettings,
  resetPromptSettingsForTests,
  setDefaultMessageViewMode,
  setPromptSendKeybind,
  usePromptSettings,
} from "./promptSettingsStore";

const STORAGE_KEY = `${brand.cliName}.promptSettings.v1`;
const originalLocalStorageDescriptor = Object.getOwnPropertyDescriptor(window, "localStorage");

afterEach(() => {
  cleanup();
  if (originalLocalStorageDescriptor) {
    Object.defineProperty(window, "localStorage", originalLocalStorageDescriptor);
  }
  window.localStorage.removeItem(STORAGE_KEY);
  resetPromptSettingsForTests();
});

describe("promptSettingsStore", () => {
  it("localStorage getter が SecurityError を送出してもクラッシュせずインメモリで動作する", () => {
    Object.defineProperty(window, "localStorage", {
      configurable: true,
      get() {
        throw new DOMException("The operation is insecure.", "SecurityError");
      },
    });

    expect(() => resetPromptSettingsForTests()).not.toThrow();
    expect(getPromptSettings()).toEqual({
      sendKeybind: "enter",
      defaultMessageViewMode: "preview",
    });

    expect(() => setPromptSendKeybind("mod_enter")).not.toThrow();
    expect(() => setDefaultMessageViewMode("raw")).not.toThrow();
    expect(getPromptSettings()).toEqual({
      sendKeybind: "mod_enter",
      defaultMessageViewMode: "raw",
    });
  });

  it("破損 JSON や \"null\" が保存されている場合は既定値へ安全にフォールバックする", () => {
    window.localStorage.setItem(STORAGE_KEY, "{broken-json");
    resetPromptSettingsForTests();
    expect(getPromptSettings()).toEqual({
      sendKeybind: "enter",
      defaultMessageViewMode: "preview",
    });

    window.localStorage.setItem(STORAGE_KEY, "null");
    resetPromptSettingsForTests();
    expect(getPromptSettings()).toEqual({
      sendKeybind: "enter",
      defaultMessageViewMode: "preview",
    });
  });

  it("useSyncExternalStore で未変更時のスナップショット参照が安定し、更新時のみ新参照へ切り替わる", () => {
    const snapshots: PromptSettings[] = [];
    function Probe() {
      const settings = usePromptSettings();
      snapshots.push(settings);
      return createElement(
        "div",
        { "data-testid": "probe" },
        `${settings.sendKeybind}:${settings.defaultMessageViewMode}`,
      );
    }

    const { rerender } = render(createElement(Probe));
    expect(snapshots.length).toBeGreaterThanOrEqual(1);
    const first = snapshots[snapshots.length - 1];
    expect(Object.is(first, getPromptSettings())).toBe(true);

    // 同値セットおよび再描画でも参照が不変であること
    act(() => {
      setPromptSendKeybind("enter");
      setDefaultMessageViewMode("preview");
    });
    rerender(createElement(Probe));
    const afterNoop = snapshots[snapshots.length - 1];
    expect(Object.is(first, afterNoop)).toBe(true);

    // 実際に変更したときだけ新参照になること
    act(() => {
      setPromptSendKeybind("mod_enter");
    });
    const afterChange = snapshots[snapshots.length - 1];
    expect(Object.is(first, afterChange)).toBe(false);
    expect(afterChange).toEqual({
      sendKeybind: "mod_enter",
      defaultMessageViewMode: "preview",
    });
  });
});
