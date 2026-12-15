import { useEffect, useState, useSyncExternalStore } from "react";
import brand from "virtual:nexum-brand";

export type BackgroundMode = "none" | "unified" | "per_view";
export type BackgroundView = "dock" | "canvas" | "inbox";
export type BackgroundSlot = "unified" | BackgroundView;

export interface BackgroundSlotSettings {
  hasImage: boolean;
  /** 背景画像の不透明度（`0.0`〜`1.0`）。 */
  opacity: number;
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
}

export const BACKGROUND_SLOTS: readonly BackgroundSlot[] = ["unified", "dock", "canvas", "inbox"];
export const BACKGROUND_IMAGE_MIME_TYPES = ["image/png", "image/jpeg", "image/webp", "image/gif", "image/avif"] as const;
export const MAX_BACKGROUND_IMAGE_BYTES = 15 * 1024 * 1024;
export const DEFAULT_BACKGROUND_OPACITY = 0.22;

const STORAGE_KEY = `${brand.cliName}.appearance.v1`;
const DB_NAME = `${brand.cliName}-appearance-v1`;
const DB_STORE = "backgrounds";
const BACKGROUND_MODES: readonly BackgroundMode[] = ["none", "unified", "per_view"];

/** 画像の形式・サイズが背景として受け付けられないときに投げる。 */
export class BackgroundImageError extends Error {
  constructor(readonly code: "unsupported_type" | "too_large") {
    super(code);
    this.name = "BackgroundImageError";
  }
}

function defaultSlots(): Record<BackgroundSlot, BackgroundSlotSettings> {
  return {
    unified: { hasImage: false, opacity: DEFAULT_BACKGROUND_OPACITY },
    dock: { hasImage: false, opacity: DEFAULT_BACKGROUND_OPACITY },
    canvas: { hasImage: false, opacity: DEFAULT_BACKGROUND_OPACITY },
    inbox: { hasImage: false, opacity: DEFAULT_BACKGROUND_OPACITY },
  };
}

function clampOpacity(value: unknown, fallback = DEFAULT_BACKGROUND_OPACITY): number {
  return typeof value === "number" && Number.isFinite(value) ? Math.min(1, Math.max(0, value)) : fallback;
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
  };
  try {
    const raw = getSafeStorage()?.getItem(STORAGE_KEY);
    const parsed = raw ? (JSON.parse(raw) as Partial<AppearanceSettings> | null) : null;
    if (!parsed || typeof parsed !== "object") return settings;
    if (BACKGROUND_MODES.includes(parsed.backgroundMode as BackgroundMode)) {
      settings.backgroundMode = parsed.backgroundMode as BackgroundMode;
    }
    if (typeof parsed.canvasDotGrid === "boolean") settings.canvasDotGrid = parsed.canvasDotGrid;
    settings.promptCardOpacity = clampOpacity(parsed.promptCardOpacity, 1);
    settings.assistantCardOpacity = clampOpacity(parsed.assistantCardOpacity, 1);
    for (const slot of BACKGROUND_SLOTS) {
      const stored = parsed.slots?.[slot];
      if (!stored || typeof stored !== "object") continue;
      settings.slots[slot] = {
        hasImage: stored.hasImage === true,
        opacity: clampOpacity(stored.opacity),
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

/** カード不透明度を CSS 変数 `--nx-prompt-card-opacity` / `--nx-assistant-card-opacity` としてルート要素へ反映する。 */
export function applyCardOpacityVars(settings: AppearanceSettings = cachedSettings): void {
  if (typeof document === "undefined") return;
  const { style } = document.documentElement;
  style.setProperty("--nx-prompt-card-opacity", String(settings.promptCardOpacity));
  style.setProperty("--nx-assistant-card-opacity", String(settings.assistantCardOpacity));
}

applyCardOpacityVars();

function persist(next: AppearanceSettings): void {
  cachedSettings = next;
  try {
    getSafeStorage()?.setItem(STORAGE_KEY, JSON.stringify(next));
  } catch {
    // 容量超過やプライベートモードではメモリ上の設定だけを保つ。
  }
  applyCardOpacityVars(next);
  notify();
}

function setSlotImage(slot: BackgroundSlot, fileName: string | null): void {
  const { opacity } = cachedSettings.slots[slot];
  const next: BackgroundSlotSettings = fileName === null ? { hasImage: false, opacity } : { hasImage: true, opacity, fileName };
  persist({ ...cachedSettings, slots: { ...cachedSettings.slots, [slot]: next } });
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
async function withStore<T>(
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

export function setBackgroundMode(backgroundMode: BackgroundMode): void {
  if (cachedSettings.backgroundMode === backgroundMode) return;
  persist({ ...cachedSettings, backgroundMode });
}

export function setBackgroundOpacity(slot: BackgroundSlot, opacity: number): void {
  const next = clampOpacity(opacity);
  if (cachedSettings.slots[slot].opacity === next) return;
  persist({ ...cachedSettings, slots: { ...cachedSettings.slots, [slot]: { ...cachedSettings.slots[slot], opacity: next } } });
}

export function setCanvasDotGrid(canvasDotGrid: boolean): void {
  if (cachedSettings.canvasDotGrid === canvasDotGrid) return;
  persist({ ...cachedSettings, canvasDotGrid });
}

export function setPromptCardOpacity(opacity: number): void {
  const promptCardOpacity = clampOpacity(opacity, 1);
  if (cachedSettings.promptCardOpacity === promptCardOpacity) return;
  persist({ ...cachedSettings, promptCardOpacity });
}

export function setAssistantCardOpacity(opacity: number): void {
  const assistantCardOpacity = clampOpacity(opacity, 1);
  if (cachedSettings.assistantCardOpacity === assistantCardOpacity) return;
  persist({ ...cachedSettings, assistantCardOpacity });
}

export function resetCardOpacities(): void {
  if (cachedSettings.promptCardOpacity === 1 && cachedSettings.assistantCardOpacity === 1) return;
  persist({ ...cachedSettings, promptCardOpacity: 1, assistantCardOpacity: 1 });
}

/** 画像を検証してスロットへ保存する。IndexedDB へ書けないときはこのページの間だけメモリに保持する。 */
export async function saveBackgroundImage(slot: BackgroundSlot, file: File): Promise<void> {
  if (!(BACKGROUND_IMAGE_MIME_TYPES as readonly string[]).includes(file.type)) {
    throw new BackgroundImageError("unsupported_type");
  }
  if (file.size > MAX_BACKGROUND_IMAGE_BYTES) throw new BackgroundImageError("too_large");
  const stored = await withStore("readwrite", (store) => store.put(file, slot));
  if (stored.ok) memoryBlobs.delete(slot);
  else memoryBlobs.set(slot, file);
  revisions = { ...revisions, [slot]: revisions[slot] + 1 };
  setSlotImage(slot, file.name);
}

export async function removeBackgroundImage(slot: BackgroundSlot): Promise<void> {
  memoryBlobs.delete(slot);
  await withStore("readwrite", (store) => store.delete(slot));
  revisions = { ...revisions, [slot]: revisions[slot] + 1 };
  setSlotImage(slot, null);
}

export async function loadBackgroundBlob(slot: BackgroundSlot): Promise<Blob | null> {
  const memory = memoryBlobs.get(slot);
  if (memory) return memory;
  const stored = await withStore<unknown>("readonly", (store) => store.get(slot));
  return stored.ok && stored.value instanceof Blob ? stored.value : null;
}

/** ビューに表示する画像のスロット。背景なし・画像未設定なら `null`。 */
export function activeBackgroundSlot(settings: AppearanceSettings, view: BackgroundView): BackgroundSlot | null {
  if (settings.backgroundMode === "none") return null;
  const slot = settings.backgroundMode === "unified" ? "unified" : view;
  return settings.slots[slot].hasImage ? slot : null;
}

/**
 * ビューの背景画像の ObjectURL を返す。スロット・画像が変わるときとアンマウント時に古い URL を解放する。
 * 背景なしのときは IndexedDB を開かない。
 */
export function useViewBackgroundUrl(view: BackgroundView): string | null {
  const slot = activeBackgroundSlot(useAppearanceSettings(), view);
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

export function resetAppearanceSettingsForTests(): void {
  memoryBlobs.clear();
  dbPromise = null;
  revisions = { unified: 0, dock: 0, canvas: 0, inbox: 0 };
  cachedSettings = loadFromStorage();
  applyCardOpacityVars();
  notify();
}
