import {
  bumpBackgroundRevision,
  clampAppearanceOpacity,
  clampAppearancePosition,
  clampAppearanceScale,
  clampChatFontSize,
  DEFAULT_APPEARANCE_TRANSFORM,
  DEFAULT_CHAT_FONT_SIZE,
  emptyAppearanceSlot,
  getAppearanceSettings,
  persistAppearanceSettings,
  setMemoryBackgroundBlob,
  withAppearanceDbStore,
  type BackgroundFit,
  type BackgroundMode,
  type BackgroundSlot,
  type BackgroundSlotSettings,
} from "./appearanceStore";

export const BACKGROUND_IMAGE_MIME_TYPES = ["image/png", "image/jpeg", "image/webp", "image/gif", "image/avif"] as const;
export const MAX_BACKGROUND_IMAGE_BYTES = 15 * 1024 * 1024;

/** 画像の形式・サイズが背景として受け付けられないときに投げる。 */
export class BackgroundImageError extends Error {
  constructor(readonly code: "unsupported_type" | "too_large") {
    super(code);
    this.name = "BackgroundImageError";
  }
}

/** 画像を差し替え・削除したスロットは、前の画像に合わせた位置・拡大を引き継がず既定へ戻す。 */
function setSlotImage(slot: BackgroundSlot, fileName: string | null): void {
  const cached = getAppearanceSettings();
  const next = emptyAppearanceSlot(cached.slots[slot].opacity);
  if (fileName !== null) Object.assign(next, { hasImage: true, fileName });
  persistAppearanceSettings({ ...cached, slots: { ...cached.slots, [slot]: next } });
}

function updateSlot(slot: BackgroundSlot, patch: Partial<BackgroundSlotSettings>): void {
  const cached = getAppearanceSettings();
  const current = cached.slots[slot];
  if ((Object.keys(patch) as (keyof BackgroundSlotSettings)[]).every((key) => current[key] === patch[key])) return;
  persistAppearanceSettings({ ...cached, slots: { ...cached.slots, [slot]: { ...current, ...patch } } });
}

export function setBackgroundMode(backgroundMode: BackgroundMode): void {
  const cached = getAppearanceSettings();
  if (cached.backgroundMode === backgroundMode) return;
  persistAppearanceSettings({ ...cached, backgroundMode });
}

export function setBackgroundOpacity(slot: BackgroundSlot, opacity: number): void {
  updateSlot(slot, { opacity: clampAppearanceOpacity(opacity) });
}

/** 表示位置を `0`〜`100` の整数 % に丸めて保存する。 */
export function setBackgroundPosition(slot: BackgroundSlot, positionX: number, positionY: number): void {
  updateSlot(slot, { positionX: clampAppearancePosition(positionX), positionY: clampAppearancePosition(positionY) });
}

/** 拡大率を `0.5`〜`3.0`、小数 2 桁に丸めて保存する。 */
export function setBackgroundScale(slot: BackgroundSlot, scale: number): void {
  updateSlot(slot, { scale: clampAppearanceScale(scale) });
}

export function setBackgroundFit(slot: BackgroundSlot, fit: BackgroundFit): void {
  updateSlot(slot, { fit });
}

/** 位置・拡大率・フィットを既定へ戻す。画像と不透明度は保つ。 */
export function resetBackgroundTransform(slot: BackgroundSlot): void {
  updateSlot(slot, DEFAULT_APPEARANCE_TRANSFORM);
}

export function setCanvasDotGrid(canvasDotGrid: boolean): void {
  const cached = getAppearanceSettings();
  if (cached.canvasDotGrid === canvasDotGrid) return;
  persistAppearanceSettings({ ...cached, canvasDotGrid });
}

export function setPromptCardOpacity(opacity: number): void {
  const cached = getAppearanceSettings();
  const promptCardOpacity = clampAppearanceOpacity(opacity, 1);
  if (cached.promptCardOpacity === promptCardOpacity) return;
  persistAppearanceSettings({ ...cached, promptCardOpacity });
}

export function setAssistantCardOpacity(opacity: number): void {
  const cached = getAppearanceSettings();
  const assistantCardOpacity = clampAppearanceOpacity(opacity, 1);
  if (cached.assistantCardOpacity === assistantCardOpacity) return;
  persistAppearanceSettings({ ...cached, assistantCardOpacity });
}

export function resetCardOpacities(): void {
  const cached = getAppearanceSettings();
  if (cached.promptCardOpacity === 1 && cached.assistantCardOpacity === 1) return;
  persistAppearanceSettings({ ...cached, promptCardOpacity: 1, assistantCardOpacity: 1 });
}

/** 文字サイズを `12`〜`18` の整数 px に丸めて保存する。 */
export function setChatFontSize(px: number): void {
  const cached = getAppearanceSettings();
  const chatFontSize = clampChatFontSize(px);
  if (cached.chatFontSize === chatFontSize) return;
  persistAppearanceSettings({ ...cached, chatFontSize });
}

export function resetChatFontSize(): void {
  setChatFontSize(DEFAULT_CHAT_FONT_SIZE);
}

/** 画像を検証してスロットへ保存する。IndexedDB へ書けないときはこのページの間だけメモリに保持する。 */
export async function saveBackgroundImage(slot: BackgroundSlot, file: File): Promise<void> {
  if (!(BACKGROUND_IMAGE_MIME_TYPES as readonly string[]).includes(file.type)) {
    throw new BackgroundImageError("unsupported_type");
  }
  if (file.size > MAX_BACKGROUND_IMAGE_BYTES) throw new BackgroundImageError("too_large");
  const stored = await withAppearanceDbStore("readwrite", (store) => store.put(file, slot));
  setMemoryBackgroundBlob(slot, stored.ok ? null : file);
  bumpBackgroundRevision(slot);
  setSlotImage(slot, file.name);
}

export async function removeBackgroundImage(slot: BackgroundSlot): Promise<void> {
  setMemoryBackgroundBlob(slot, null);
  await withAppearanceDbStore("readwrite", (store) => store.delete(slot));
  bumpBackgroundRevision(slot);
  setSlotImage(slot, null);
}
