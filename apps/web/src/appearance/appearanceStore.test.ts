import { readFileSync } from "node:fs";
import { act, cleanup, render, renderHook } from "@testing-library/react";
import { createElement } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import brand from "virtual:nexum-brand";
import {
  BackgroundImageError,
  MAX_BACKGROUND_IMAGE_BYTES,
  removeBackgroundImage,
  resetBackgroundTransform,
  resetCardOpacities,
  resetChatFontSize,
  saveBackgroundImage,
  setAssistantCardOpacity,
  setBackgroundFit,
  setBackgroundMode,
  setBackgroundOpacity,
  setBackgroundPosition,
  setBackgroundScale,
  setCanvasDotGrid,
  setChatFontSize,
  setPromptCardOpacity,
} from "./appearanceActions";
import {
  DEFAULT_BACKGROUND_OPACITY,
  buildBackgroundImageStyle,
  getAppearanceSettings,
  loadBackgroundBlob,
  resetAppearanceSettingsForTests,
  useSlotBackgroundUrl,
  useViewBackgroundUrl,
} from "./appearanceStore";
import { ViewBackgroundLayer } from "./ViewBackgroundLayer";

const STORAGE_KEY = `${brand.cliName}.appearance.v1`;
const DEFAULT_TRANSFORM = { positionX: 50, positionY: 50, scale: 1, fit: "cover" };

function image(name = "bg.png", type = "image/png"): File {
  return new File(["image"], name, { type });
}

/**
 * 操作結果をトランザクションの完了で通知する最小の偽物。
 * `abortWrites` のときは書込みを反映せず、commit 時の容量超過と同じく `onabort` を通知する。
 */
function fakeIndexedDb({ abortWrites = false } = {}) {
  const data = new Map<string, unknown>();
  const transaction = () => {
    const tx = {} as { oncomplete?: () => void; onabort?: () => void; objectStore: () => typeof store };
    const run = <T>(produce: () => T, write: boolean) => {
      const req = {} as { result?: T };
      queueMicrotask(() => {
        if (write && abortWrites) return tx.onabort?.();
        req.result = produce();
        tx.oncomplete?.();
      });
      return req;
    };
    const store = {
      put: (value: unknown, key: string) => run(() => void data.set(key, value), true),
      get: (key: string) => run(() => data.get(key), false),
      delete: (key: string) => run(() => void data.delete(key), true),
    };
    tx.objectStore = () => store;
    return tx;
  };
  const db = { transaction, createObjectStore: vi.fn() };
  const open = vi.fn(() => {
    const req = {} as { result: unknown; onupgradeneeded?: () => void; onsuccess?: () => void };
    queueMicrotask(() => {
      req.result = db;
      req.onupgradeneeded?.();
      req.onsuccess?.();
    });
    return req;
  });
  return { data, open, db };
}

describe("appearanceStore", () => {
  let urls: string[];
  const revoked: string[] = [];

  beforeEach(() => {
    urls = [];
    revoked.length = 0;
    let seq = 0;
    URL.createObjectURL = vi.fn(() => {
      const url = `blob:test/${++seq}`;
      urls.push(url);
      return url;
    });
    URL.revokeObjectURL = vi.fn((url: string) => void revoked.push(url));
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    localStorage.clear();
    resetAppearanceSettingsForTests();
  });

  it("既定は背景なし・不透明度 0.22・ドット背景あり、変更しない限り同じ参照を返す", () => {
    const settings = getAppearanceSettings();
    expect(settings.backgroundMode).toBe("none");
    expect(settings.canvasDotGrid).toBe(true);
    expect(Object.values(settings.slots).every((slot) => !slot.hasImage && slot.opacity === DEFAULT_BACKGROUND_OPACITY)).toBe(true);
    expect(getAppearanceSettings()).toBe(settings);
    setBackgroundMode("none");
    expect(getAppearanceSettings()).toBe(settings);
  });

  it("保存済み設定を検証して読み込み、不正値は既定へ戻し、壊れた JSON でも落ちない", () => {
    localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({
        backgroundMode: "per_view",
        canvasDotGrid: false,
        slots: { dock: { hasImage: true, opacity: 3, fileName: "dock.webp" }, canvas: { opacity: "x" }, bogus: {} },
      }),
    );
    resetAppearanceSettingsForTests();
    const settings = getAppearanceSettings();
    expect(settings.backgroundMode).toBe("per_view");
    expect(settings.canvasDotGrid).toBe(false);
    expect(settings.slots.dock).toEqual({ hasImage: true, opacity: 1, ...DEFAULT_TRANSFORM, fileName: "dock.webp" });
    expect(settings.slots.canvas).toEqual({ hasImage: false, opacity: DEFAULT_BACKGROUND_OPACITY, ...DEFAULT_TRANSFORM });

    localStorage.setItem(STORAGE_KEY, "{broken");
    resetAppearanceSettingsForTests();
    expect(getAppearanceSettings().backgroundMode).toBe("none");
  });

  it("不透明度を 0〜1 に丸め、モード・ドット背景と合わせて localStorage へ保存する", () => {
    setBackgroundOpacity("canvas", -0.5);
    setBackgroundOpacity("dock", 0.6);
    setBackgroundMode("unified");
    setCanvasDotGrid(false);
    const stored = JSON.parse(localStorage.getItem(STORAGE_KEY)!);
    expect(stored.slots.canvas.opacity).toBe(0);
    expect(stored.slots.dock.opacity).toBe(0.6);
    expect(stored.backgroundMode).toBe("unified");
    expect(stored.canvasDotGrid).toBe(false);
  });

  it("カード不透明度は既定 1 で、0〜1 に丸めて保存し CSS 変数へ即時反映する", () => {
    const root = document.documentElement.style;
    expect(getAppearanceSettings()).toMatchObject({ promptCardOpacity: 1, assistantCardOpacity: 1 });
    expect(root.getPropertyValue("--nx-prompt-card-opacity")).toBe("1");

    setPromptCardOpacity(0.35);
    setAssistantCardOpacity(7);
    expect(root.getPropertyValue("--nx-prompt-card-opacity")).toBe("0.35");
    expect(root.getPropertyValue("--nx-assistant-card-opacity")).toBe("1");
    setAssistantCardOpacity(-1);
    expect(root.getPropertyValue("--nx-assistant-card-opacity")).toBe("0");
    const stored = JSON.parse(localStorage.getItem(STORAGE_KEY)!);
    expect(stored).toMatchObject({ promptCardOpacity: 0.35, assistantCardOpacity: 0 });

    resetCardOpacities();
    expect(getAppearanceSettings()).toMatchObject({ promptCardOpacity: 1, assistantCardOpacity: 1 });
    expect(root.getPropertyValue("--nx-assistant-card-opacity")).toBe("1");
  });

  it("カード不透明度のない旧保存データ・不正値は既定 1 で読み込む", () => {
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ backgroundMode: "unified", assistantCardOpacity: "x" }));
    resetAppearanceSettingsForTests();
    expect(getAppearanceSettings()).toMatchObject({ backgroundMode: "unified", promptCardOpacity: 1, assistantCardOpacity: 1 });
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ promptCardOpacity: 0.5 }));
    resetAppearanceSettingsForTests();
    expect(getAppearanceSettings().promptCardOpacity).toBe(0.5);
    expect(document.documentElement.style.getPropertyValue("--nx-prompt-card-opacity")).toBe("0.5");
  });

  it("文字サイズは既定 14px で、12〜18 の整数に丸めて保存し CSS 変数へ即時反映する", () => {
    const cssSize = () => document.documentElement.style.getPropertyValue("--nx-chat-font-size");
    expect(getAppearanceSettings().chatFontSize).toBe(14);
    expect(cssSize()).toBe("14px");

    setChatFontSize(15.6);
    expect(cssSize()).toBe("16px");
    expect(JSON.parse(localStorage.getItem(STORAGE_KEY)!).chatFontSize).toBe(16);
    const before = getAppearanceSettings();
    setChatFontSize(16);
    expect(getAppearanceSettings()).toBe(before);
    setChatFontSize(40);
    expect(cssSize()).toBe("18px");
    setChatFontSize(1);
    expect(cssSize()).toBe("12px");

    resetChatFontSize();
    expect(getAppearanceSettings().chatFontSize).toBe(14);
    expect(cssSize()).toBe("14px");
  });

  it.each([
    [undefined, 14],
    ["16", 14],
    [99, 18],
    [12.4, 12],
    [17, 17],
  ])("保存済みの文字サイズ %s を %ipx として読み込む", (stored, expected) => {
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ promptCardOpacity: 0.5, chatFontSize: stored }));
    resetAppearanceSettingsForTests();
    expect(getAppearanceSettings()).toMatchObject({ promptCardOpacity: 0.5, chatFontSize: expected });
    expect(document.documentElement.style.getPropertyValue("--nx-chat-font-size")).toBe(`${expected}px`);
  });

  it("リッチ表示の用語注釈は見出しの文字サイズと行間を継承する", () => {
    const css = readFileSync("src/views/workspace-dock.css", "utf8");
    const rule = css.match(/\.rm-body \.message-body\s*\{([^}]*)\}/)?.[1];
    expect(rule).toContain("font-size: inherit");
    expect(rule).toContain("line-height: inherit");
  });

  it("位置・拡大率のない旧保存データ・不正値・範囲外の値を既定へ戻すか丸めて読み込む", () => {
    localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({
        slots: {
          dock: { hasImage: true, opacity: 0.5, positionX: -20, positionY: 140, scale: 9, fit: "contain" },
          canvas: { hasImage: true, opacity: 0.5, positionX: "x", positionY: null, scale: 0.1, fit: "stretch" },
        },
      }),
    );
    resetAppearanceSettingsForTests();
    const { slots } = getAppearanceSettings();
    expect(slots.dock).toMatchObject({ positionX: 0, positionY: 100, scale: 3, fit: "contain" });
    expect(slots.canvas).toMatchObject({ positionX: 50, positionY: 50, scale: 0.5, fit: "cover" });
    expect(slots.inbox).toMatchObject(DEFAULT_TRANSFORM);
  });

  it("位置・拡大率・フィットを丸めて保存し、変化しない更新は書き込まず、リセットで不透明度を保って既定へ戻す", () => {
    setBackgroundOpacity("dock", 0.6);
    setBackgroundPosition("dock", 12.6, 140);
    setBackgroundScale("dock", 1.234);
    setBackgroundFit("dock", "contain");
    expect(getAppearanceSettings().slots.dock).toMatchObject({ opacity: 0.6, positionX: 13, positionY: 100, scale: 1.23, fit: "contain" });
    expect(JSON.parse(localStorage.getItem(STORAGE_KEY)!).slots.dock).toMatchObject({ positionX: 13, scale: 1.23, fit: "contain" });

    setBackgroundScale("dock", 0.1);
    expect(getAppearanceSettings().slots.dock.scale).toBe(0.5);
    setBackgroundScale("dock", 7);
    expect(getAppearanceSettings().slots.dock.scale).toBe(3);

    const before = getAppearanceSettings();
    setBackgroundPosition("dock", 13, 100);
    setBackgroundFit("dock", "contain");
    expect(getAppearanceSettings()).toBe(before);

    resetBackgroundTransform("dock");
    expect(getAppearanceSettings().slots.dock).toMatchObject({ opacity: 0.6, ...DEFAULT_TRANSFORM });
    const reset = getAppearanceSettings();
    resetBackgroundTransform("dock");
    expect(getAppearanceSettings()).toBe(reset);
  });

  it("画像の差し替え・削除では位置・拡大率を既定へ戻し、不透明度は保つ", async () => {
    await saveBackgroundImage("canvas", image("one.png"));
    setBackgroundOpacity("canvas", 0.4);
    setBackgroundPosition("canvas", 10, 20);
    setBackgroundScale("canvas", 2);
    await saveBackgroundImage("canvas", image("two.png"));
    expect(getAppearanceSettings().slots.canvas).toEqual({ hasImage: true, opacity: 0.4, ...DEFAULT_TRANSFORM, fileName: "two.png" });
    setBackgroundFit("canvas", "contain");
    await removeBackgroundImage("canvas");
    expect(getAppearanceSettings().slots.canvas).toEqual({ hasImage: false, opacity: 0.4, ...DEFAULT_TRANSFORM });
  });

  it("buildBackgroundImageStyle は位置を原点に拡大し、等倍では transform を付けない", () => {
    expect(buildBackgroundImageStyle("blob:x", { opacity: 0.3, positionX: 20, positionY: 80, scale: 1.5, fit: "contain" })).toEqual({
      backgroundImage: 'url("blob:x")',
      opacity: 0.3,
      backgroundSize: "contain",
      backgroundPosition: "20% 80%",
      transformOrigin: "20% 80%",
      transform: "scale(1.5)",
    });
    expect(buildBackgroundImageStyle("blob:x", { opacity: 1, ...DEFAULT_TRANSFORM, fit: "cover" })).not.toHaveProperty("transform");
  });

  it("cover は保存済みの縮小率でも等倍で覆い、contain は縮小率をそのまま使う", () => {
    const slot = { opacity: 1, positionX: 0, positionY: 100, scale: 0.75 };
    expect(buildBackgroundImageStyle("blob:x", { ...slot, fit: "cover" })).not.toHaveProperty("transform");
    expect(buildBackgroundImageStyle("blob:x", { ...slot, scale: 1.5, fit: "cover" }).transform).toBe("scale(1.5)");
    expect(buildBackgroundImageStyle("blob:x", { ...slot, fit: "contain" }).transform).toBe("scale(0.75)");
  });

  it("許可外の MIME と 15 MiB 超の画像を拒否する", async () => {
    await expect(saveBackgroundImage("dock", image("a.svg", "image/svg+xml"))).rejects.toMatchObject({ code: "unsupported_type" });
    const huge = image("big.png");
    Object.defineProperty(huge, "size", { value: MAX_BACKGROUND_IMAGE_BYTES + 1 });
    await expect(saveBackgroundImage("dock", huge)).rejects.toBeInstanceOf(BackgroundImageError);
    expect(getAppearanceSettings().slots.dock.hasImage).toBe(false);
  });

  it("画像 Blob は IndexedDB に、メタデータだけを localStorage に保存する", async () => {
    const idb = fakeIndexedDb();
    vi.stubGlobal("indexedDB", idb);
    const file = image("photo.jpg", "image/jpeg");
    await saveBackgroundImage("inbox", file);
    expect(idb.open).toHaveBeenCalledWith(`${brand.cliName}-appearance-v1`, 1);
    expect(idb.db.createObjectStore).toHaveBeenCalledWith("backgrounds");
    expect(idb.data.get("inbox")).toBe(file);
    expect(getAppearanceSettings().slots.inbox).toMatchObject({ hasImage: true, fileName: "photo.jpg" });
    expect(localStorage.getItem(STORAGE_KEY)).not.toContain("image");
    expect(await loadBackgroundBlob("inbox")).toBe(file);

    await removeBackgroundImage("inbox");
    expect(idb.data.has("inbox")).toBe(false);
    expect(getAppearanceSettings().slots.inbox).toEqual({ hasImage: false, opacity: DEFAULT_BACKGROUND_OPACITY, ...DEFAULT_TRANSFORM });
  });

  it("IndexedDB が使えない・例外を投げるときはメモリへ保持する", async () => {
    vi.stubGlobal("indexedDB", {
      open: () => {
        throw new Error("blocked");
      },
    });
    const file = image();
    await saveBackgroundImage("dock", file);
    expect(await loadBackgroundBlob("dock")).toBe(file);
    expect(getAppearanceSettings().slots.dock.hasImage).toBe(true);
  });

  it("commit が abort したときはメモリへ退避する", async () => {
    const idb = fakeIndexedDb({ abortWrites: true });
    vi.stubGlobal("indexedDB", idb);
    const file = image();
    await saveBackgroundImage("canvas", file);
    expect(idb.data.has("canvas")).toBe(false);
    expect(await loadBackgroundBlob("canvas")).toBe(file);
    expect(getAppearanceSettings().slots.canvas.hasImage).toBe(true);
  });

  it("背景なしでは IndexedDB を開かず、表示中の ObjectURL は差し替え・モード変更・アンマウントで解放する", async () => {
    const idb = fakeIndexedDb();
    vi.stubGlobal("indexedDB", idb);
    const { result, unmount } = renderHook(() => useViewBackgroundUrl("canvas"));
    expect(result.current).toBeNull();
    expect(idb.open).not.toHaveBeenCalled();

    await act(async () => {
      await saveBackgroundImage("unified", image("one.png"));
    });
    expect(result.current).toBeNull();
    await act(async () => setBackgroundMode("unified"));
    expect(result.current).toBe("blob:test/1");

    await act(async () => {
      await saveBackgroundImage("unified", image("two.png"));
    });
    expect(revoked).toEqual(["blob:test/1"]);
    expect(result.current).toBe("blob:test/2");

    await act(async () => setBackgroundMode("per_view"));
    expect(revoked).toEqual(["blob:test/1", "blob:test/2"]);
    expect(result.current).toBeNull();

    await act(async () => setBackgroundMode("unified"));
    expect(result.current).toBe("blob:test/3");
    unmount();
    expect(revoked).toEqual(["blob:test/1", "blob:test/2", "blob:test/3"]);
  });

  it("useSlotBackgroundUrl は画像未設定・null のスロットで IndexedDB を開かず、画像があればモードに関係なく読み込む", async () => {
    const idb = fakeIndexedDb();
    vi.stubGlobal("indexedDB", idb);
    const { result, rerender } = renderHook(({ slot }) => useSlotBackgroundUrl(slot), {
      initialProps: { slot: "dock" as "dock" | null },
    });
    expect(result.current).toBeNull();
    expect(idb.open).not.toHaveBeenCalled();
    await act(async () => {
      await saveBackgroundImage("dock", image());
    });
    expect(getAppearanceSettings().backgroundMode).toBe("none");
    expect(result.current).toBe("blob:test/1");
    rerender({ slot: null });
    expect(result.current).toBeNull();
    expect(revoked).toEqual(["blob:test/1"]);
  });

  it("ViewBackgroundLayer はスロットの不透明度で操作を受けない背面レイヤーを描画する", async () => {
    const { container } = render(createElement(ViewBackgroundLayer, { view: "dock" }));
    expect(container.querySelector(".view-bg-layer")).toBeNull();
    await act(async () => {
      await saveBackgroundImage("dock", image());
      setBackgroundOpacity("dock", 0.4);
      setBackgroundMode("per_view");
    });
    const layer = container.querySelector(".view-bg-layer")!;
    expect(layer.getAttribute("aria-hidden")).toBe("true");
    expect(layer.getAttribute("data-view")).toBe("dock");
    const img = layer.querySelector<HTMLElement>(".view-bg-image")!;
    expect(img.style.opacity).toBe("0.4");
    expect(img.style.backgroundImage).toContain(urls[0]);
    expect(img.style.backgroundSize).toBe("cover");
    expect(img.style.backgroundPosition).toBe("50% 50%");
    expect(img.style.transform).toBe("");

    act(() => {
      setBackgroundPosition("dock", 0, 100);
      setBackgroundScale("dock", 2);
      setBackgroundFit("dock", "contain");
    });
    expect(img.style.backgroundSize).toBe("contain");
    expect(img.style.backgroundPosition).toBe("0% 100%");
    expect(img.style.transformOrigin).toBe("0% 100%");
    expect(img.style.transform).toBe("scale(2)");
  });

  it("localStorage の小数 position / 過剰精度 scale も読込時に丸めて正規化する", () => {
    localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({
        backgroundMode: "unified",
        slots: { unified: { hasImage: true, opacity: 0.5, positionX: 12.6, positionY: 87.4, scale: 1.2345, fit: "contain" } },
      }),
    );
    resetAppearanceSettingsForTests();
    expect(getAppearanceSettings().slots.unified).toMatchObject({
      positionX: 13,
      positionY: 87,
      scale: 1.23,
      fit: "contain",
    });
  });
});
