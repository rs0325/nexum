import { act, cleanup, render, renderHook } from "@testing-library/react";
import { createElement } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import brand from "virtual:nexum-brand";
import {
  BackgroundImageError,
  DEFAULT_BACKGROUND_OPACITY,
  MAX_BACKGROUND_IMAGE_BYTES,
  getAppearanceSettings,
  loadBackgroundBlob,
  removeBackgroundImage,
  resetAppearanceSettingsForTests,
  resetCardOpacities,
  setAssistantCardOpacity,
  saveBackgroundImage,
  setBackgroundMode,
  setBackgroundOpacity,
  setCanvasDotGrid,
  setPromptCardOpacity,
  useViewBackgroundUrl,
} from "./appearanceStore";
import { ViewBackgroundLayer } from "./ViewBackgroundLayer";

const STORAGE_KEY = `${brand.cliName}.appearance.v1`;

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
    expect(settings.slots.dock).toEqual({ hasImage: true, opacity: 1, fileName: "dock.webp" });
    expect(settings.slots.canvas).toEqual({ hasImage: false, opacity: DEFAULT_BACKGROUND_OPACITY });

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
    expect(getAppearanceSettings().slots.inbox).toEqual({ hasImage: false, opacity: DEFAULT_BACKGROUND_OPACITY });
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
  });
});
