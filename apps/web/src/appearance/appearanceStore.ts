import { useEffect, useState, useSyncExternalStore, type CSSProperties } from "react";
import brand from "virtual:nexum-brand";

export type BackgroundMode = "none" | "unified" | "per_view";
export type BackgroundView = "dock" | "canvas" | "inbox";
export type BackgroundSlot = "unified" | BackgroundView;
export type BackgroundFit = "cover" | "contain";

export interface BackgroundSlotSettings {
  hasImage: boolean;
  /** 背景画像の不透明度（`0.0`〜`1.0`）。 */
  opacity: number;
  /** 水平方向の表示位置（`0`〜`100` %、既定 `50`）。 */
  positionX: number;
  /** 垂直方向の表示位置（`0`〜`100` %、既定 `50`）。 */
  positionY: number;
  /** 拡大率（`0.5`〜`3.0`、既定 `1.0`）。 */
  scale: number;
  /** 表示フィット方式（既定 `"cover"`）。 */
  fit: BackgroundFit;
  fileName?: string;
}

export interface AppearanceSettings {
  backgroundMode: BackgroundMode;
  slots: Record<BackgroundSlot, BackgroundSlotSettings>;
  canvasDotGrid: boolean;
  /** 入力欄・送信済みプロンプトのカード背景の不透明度（`0.0`〜`1.0`）。 */
  promptCardOpacity: number;
  /** エージェント出力カード背景の不透明度（`0.0`〜`1.0`）。 */
  assistantCardOpacity: number;
  /** プロンプト・応答・入力欄の文字サイズ（`12`〜`18` の整数 px、既定 `14`）。 */
  chatFontSize: number;
}

export const DEFAULT_CHAT_FONT_SIZE = 14;
export const MIN_CHAT_FONT_SIZE = 12;
export const MAX_CHAT_FONT_SIZE = 18;
export const BACKGROUND_SLOTS: readonly BackgroundSlot[] = ["unified", "dock", "canvas", "inbox"];
export const DEFAULT_BACKGROUND_OPACITY = 0.22;
export const DEFAULT_BACKGROUND_POSITION = 50;
export const DEFAULT_BACKGROUND_SCALE = 1;
export const MIN_BACKGROUND_SCALE = 0.5;
export const MAX_BACKGROUND_SCALE = 3;
export const DEFAULT_BACKGROUND_FIT: BackgroundFit = "cover";

export const DEFAULT_APPEARANCE_TRANSFORM = {
  positionX: DEFAULT_BACKGROUND_POSITION,
  positionY: DEFAULT_BACKGROUND_POSITION,
  scale: DEFAULT_BACKGROUND_SCALE,
  fit: DEFAULT_BACKGROUND_FIT,
};

const STORAGE_KEY = `${brand.cliName}.appearance.v1`;
const DB_NAME = `${brand.cliName}-appearance-v1`;
const DB_STORE = "backgrounds";
const BACKGROUND_MODES: readonly BackgroundMode[] = ["none", "unified", "per_view"];

export function emptyAppearanceSlot(opacity = DEFAULT_BACKGROUND_OPACITY): BackgroundSlotSettings {
  return { hasImage: false, opacity, ...DEFAULT_APPEARANCE_TRANSFORM };
}

function defaultSlots(): Record<BackgroundSlot, BackgroundSlotSettings> {
  return { unified: emptyAppearanceSlot(), dock: emptyAppearanceSlot(), canvas: emptyAppearanceSlot(), inbox: emptyAppearanceSlot() };
}

function clamp(value: unknown, min: number, max: number, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value) ? Math.min(max, Math.max(min, value)) : fallback;
}

export function clampAppearanceOpacity(value: unknown, fallback = DEFAULT_BACKGROUND_OPACITY): number {
  return clamp(value, 0, 1, fallback);
}

export function clampAppearancePosition(value: unknown): number {
  return Math.round(clamp(value, 0, 100, DEFAULT_BACKGROUND_POSITION));
}

export function clampAppearanceScale(value: unknown): number {
  return Math.round(clamp(value, MIN_BACKGROUND_SCALE, MAX_BACKGROUND_SCALE, DEFAULT_BACKGROUND_SCALE) * 100) / 100;
}

export function clampChatFontSize(value: unknown): number {
  return Math.round(clamp(value, MIN_CHAT_FONT_SIZE, MAX_CHAT_FONT_SIZE, DEFAULT_CHAT_FONT_SIZE));
}

function getSafeStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage ?? null;
  } catch {
    return null;
  }
}

function loadFromStorage(): AppearanceSettings {
  const settings: AppearanceSettings = {
    backgroundMode: "none",
    slots: defaultSlots(),
    canvasDotGrid: true,
    promptCardOpacity: 1,
    assistantCardOpacity: 1,
    chatFontSize: DEFAULT_CHAT_FONT_SIZE,
  };
  try {
    const raw = getSafeStorage()?.getItem(STORAGE_KEY);
    const parsed = raw ? (JSON.parse(raw) as Partial<AppearanceSettings> | null) : null;
    if (!parsed || typeof parsed !== "object") return settings;
    if (BACKGROUND_MODES.includes(parsed.backgroundMode as BackgroundMode)) {
      settings.backgroundMode = parsed.backgroundMode as BackgroundMode;
    }
    if (typeof parsed.canvasDotGrid === "boolean") settings.canvasDotGrid = parsed.canvasDotGrid;
    settings.promptCardOpacity = clampAppearanceOpacity(parsed.promptCardOpacity, 1);
    settings.assistantCardOpacity = clampAppearanceOpacity(parsed.assistantCardOpacity, 1);
    settings.chatFontSize = clampChatFontSize(parsed.chatFontSize);
    for (const slot of BACKGROUND_SLOTS) {
      const stored = parsed.slots?.[slot];
      if (!stored || typeof stored !== "object") continue;
      settings.slots[slot] = {
        hasImage: stored.hasImage === true,
        opacity: clampAppearanceOpacity(stored.opacity),
        positionX: clampAppearancePosition(stored.positionX),
        positionY: clampAppearancePosition(stored.positionY),
        scale: clampAppearanceScale(stored.scale),
        fit: stored.fit === "contain" ? "contain" : "cover",
        ...(typeof stored.fileName === "string" ? { fileName: stored.fileName } : {}),
      };
    }
    return settings;
  } catch {
    return settings;
  }
}

const listeners = new Set<() => void>();
let cachedSettings: AppearanceSettings = loadFromStorage();
/** 画像を差し替えたスロットの世代。同じ名前の画像へ差し替えても ObjectURL を作り直す。 */
let revisions: Record<BackgroundSlot, number> = { unified: 0, dock: 0, canvas: 0, inbox: 0 };
/** IndexedDB が使えないときの保存先。 */
const memoryBlobs = new Map<BackgroundSlot, Blob>();
let dbPromise: Promise<IDBDatabase | null> | null = null;

function notify(): void {
  for (const listener of listeners) listener();
}

/**
 * カード不透明度と文字サイズを CSS 変数 `--nx-prompt-card-opacity` / `--nx-assistant-card-opacity` /
 * `--nx-chat-font-size` としてルート要素へ反映する。
 */
export function applyCardOpacityVars(settings: AppearanceSettings = cachedSettings): void {
  if (typeof document === "undefined") return;
  const { style } = document.documentElement;
  style.setProperty("--nx-prompt-card-opacity", String(settings.promptCardOpacity));
  style.setProperty("--nx-assistant-card-opacity", String(settings.assistantCardOpacity));
  style.setProperty("--nx-chat-font-size", `${settings.chatFontSize}px`);
}

applyCardOpacityVars();

export function persistAppearanceSettings(next: AppearanceSettings): void {
  cachedSettings = next;
  try {
    getSafeStorage()?.setItem(STORAGE_KEY, JSON.stringify(next));
  } catch {
    // 容量超過やプライベートモードではメモリ上の設定だけを保つ。
  }
  applyCardOpacityVars(next);
  notify();
}

export function setMemoryBackgroundBlob(slot: BackgroundSlot, file: Blob | null): void {
  if (file) memoryBlobs.set(slot, file);
  else memoryBlobs.delete(slot);
}

export function bumpBackgroundRevision(slot: BackgroundSlot): void {
  revisions = { ...revisions, [slot]: revisions[slot] + 1 };
}

function openDb(): Promise<IDBDatabase | null> {
  dbPromise ??= new Promise((resolve) => {
    try {
      if (typeof indexedDB === "undefined") {
        resolve(null);
        return;
      }
      const request = indexedDB.open(DB_NAME, 1);
      request.onupgradeneeded = () => request.result.createObjectStore(DB_STORE);
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
  return dbPromise;
}

/**
 * 1 件の IndexedDB 操作を行い、トランザクションの完了（commit）で結果を返す。
 * DB を開けない・操作や commit に失敗した（容量超過の abort を含む）ときは `false` を返す。
 */
export async function withAppearanceDbStore<T>(
  mode: IDBTransactionMode,
  op: (store: IDBObjectStore) => IDBRequest<T>,
): Promise<{ ok: true; value: T } | { ok: false }> {
  const db = await openDb();
  if (!db) return { ok: false };
  return new Promise((resolve) => {
    try {
      const tx = db.transaction(DB_STORE, mode);
      const request = op(tx.objectStore(DB_STORE));
      tx.oncomplete = () => resolve({ ok: true, value: request.result });
      tx.onabort = () => resolve({ ok: false });
      tx.onerror = () => resolve({ ok: false });
    } catch {
      resolve({ ok: false });
    }
  });
}

export function getAppearanceSettings(): AppearanceSettings {
  return cachedSettings;
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useAppearanceSettings(): AppearanceSettings {
  return useSyncExternalStore(subscribe, getAppearanceSettings, getAppearanceSettings);
}

/** 表示に使う倍率。`cover` は縮小すると端に余白が出るため、保存値が 1 未満でも等倍を下限にする。 */
export function effectiveBackgroundScale(slot: Pick<BackgroundSlotSettings, "scale" | "fit">): number {
  return slot.fit === "cover" ? Math.max(1, slot.scale) : slot.scale;
}

/** スロット設定から背景画像要素のインラインスタイルを作る。拡大は表示位置を原点にする。 */
export function buildBackgroundImageStyle(
  url: string,
  slot: Pick<BackgroundSlotSettings, "opacity" | "positionX" | "positionY" | "scale" | "fit">,
): CSSProperties {
  const position = `${slot.positionX}% ${slot.positionY}%`;
  const scale = effectiveBackgroundScale(slot);
  return {
    backgroundImage: `url("${url}")`,
    opacity: slot.opacity,
    backgroundSize: slot.fit,
    backgroundPosition: position,
    transformOrigin: position,
    ...(scale !== 1 ? { transform: `scale(${scale})` } : {}),
  };
}

export async function loadBackgroundBlob(slot: BackgroundSlot): Promise<Blob | null> {
  const memory = memoryBlobs.get(slot);
  if (memory) return memory;
  const stored = await withAppearanceDbStore<unknown>("readonly", (store) => store.get(slot));
  return stored.ok && stored.value instanceof Blob ? stored.value : null;
}

/** ビューに表示する画像のスロット。背景なし・画像未設定なら `null`。 */
export function activeBackgroundSlot(settings: AppearanceSettings, view: BackgroundView): BackgroundSlot | null {
  if (settings.backgroundMode === "none") return null;
  const slot = settings.backgroundMode === "unified" ? "unified" : view;
  return settings.slots[slot].hasImage ? slot : null;
}

/**
 * スロットの背景画像の ObjectURL を返す。スロット・画像が変わるときとアンマウント時に古い URL を解放する。
 * `null` や画像未設定のスロットでは IndexedDB を開かない。
 */
export function useSlotBackgroundUrl(target: BackgroundSlot | null): string | null {
  const settings = useAppearanceSettings();
  const slot = target && settings.slots[target].hasImage ? target : null;
  const revision = useSyncExternalStore(
    subscribe,
    () => (slot ? revisions[slot] : 0),
    () => 0,
  );
  const [url, setUrl] = useState<string | null>(null);
  useEffect(() => {
    if (!slot) return;
    let cancelled = false;
    let created: string | null = null;
    void loadBackgroundBlob(slot).then((blob) => {
      if (cancelled || !blob) return;
      created = URL.createObjectURL(blob);
      setUrl(created);
    });
    return () => {
      cancelled = true;
      if (created) URL.revokeObjectURL(created);
      setUrl(null);
    };
  }, [slot, revision]);
  return slot ? url : null;
}

/** ビューに表示中のスロットの背景画像の ObjectURL を返す。背景なしのときは IndexedDB を開かない。 */
export function useViewBackgroundUrl(view: BackgroundView): string | null {
  return useSlotBackgroundUrl(activeBackgroundSlot(useAppearanceSettings(), view));
}

export function resetAppearanceSettingsForTests(): void {
  memoryBlobs.clear();
  dbPromise = null;
  revisions = { unified: 0, dock: 0, canvas: 0, inbox: 0 };
  cachedSettings = loadFromStorage();
  applyCardOpacityVars();
  notify();
}
