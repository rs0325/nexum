import { useSyncExternalStore } from "react";
import brand from "virtual:nexum-brand";

export type PromptSendKeybind = "enter" | "mod_enter";
export type MessageViewMode = "preview" | "raw";
/** プロンプト入力欄の編集モード。`markdown_live` はブロック単位のライブ整形、`raw` は常時生テキスト。 */
export type ComposerInputMode = "markdown_live" | "raw";

export interface PromptSettings {
  /**
   * 旧送信キー設定。正本はキーバインド設定の `composer.submit` で、`keybindStore` が変更時に同期し、
   * 初回読込時は `mod_enter` を `Mod+Enter` として引き継ぐ。
   */
  sendKeybind: PromptSendKeybind;
  defaultMessageViewMode: MessageViewMode;
  composerInputMode: ComposerInputMode;
}

const STORAGE_KEY = `${brand.cliName}.promptSettings.v1`;

const DEFAULT_SETTINGS: PromptSettings = {
  sendKeybind: "enter",
  defaultMessageViewMode: "preview",
  composerInputMode: "markdown_live",
};

const listeners = new Set<() => void>();
let cachedSettings: PromptSettings = loadFromStorage();

function getSafeStorage(): Storage | null {
  if (typeof window === "undefined") {
    return null;
  }
  try {
    return window.localStorage ?? null;
  } catch {
    return null;
  }
}

function loadFromStorage(): PromptSettings {
  const storage = getSafeStorage();
  if (!storage) {
    return DEFAULT_SETTINGS;
  }
  try {
    const raw = storage.getItem(STORAGE_KEY);
    if (!raw) return DEFAULT_SETTINGS;
    const parsed = JSON.parse(raw) as Partial<PromptSettings> | null;
    if (!parsed || typeof parsed !== "object") {
      return DEFAULT_SETTINGS;
    }
    const sendKeybind: PromptSendKeybind =
      parsed.sendKeybind === "enter" || parsed.sendKeybind === "mod_enter"
        ? parsed.sendKeybind
        : DEFAULT_SETTINGS.sendKeybind;
    const defaultMessageViewMode: MessageViewMode =
      parsed.defaultMessageViewMode === "preview" || parsed.defaultMessageViewMode === "raw"
        ? parsed.defaultMessageViewMode
        : DEFAULT_SETTINGS.defaultMessageViewMode;
    const composerInputMode: ComposerInputMode =
      parsed.composerInputMode === "markdown_live" || parsed.composerInputMode === "raw"
        ? parsed.composerInputMode
        : DEFAULT_SETTINGS.composerInputMode;
    return { sendKeybind, defaultMessageViewMode, composerInputMode };
  } catch {
    return DEFAULT_SETTINGS;
  }
}

function persist(next: PromptSettings): void {
  cachedSettings = next;
  const storage = getSafeStorage();
  if (storage) {
    try {
      storage.setItem(STORAGE_KEY, JSON.stringify(next));
    } catch {
      // ストレージ容量超過やプライベートモード時はインメモリのみ維持する。
    }
  }
  for (const listener of listeners) {
    listener();
  }
}

export function getPromptSettings(): PromptSettings {
  return cachedSettings;
}

export function setPromptSendKeybind(sendKeybind: PromptSendKeybind): void {
  if (cachedSettings.sendKeybind === sendKeybind) return;
  persist({ ...cachedSettings, sendKeybind });
}

export function setDefaultMessageViewMode(defaultMessageViewMode: MessageViewMode): void {
  if (cachedSettings.defaultMessageViewMode === defaultMessageViewMode) return;
  persist({ ...cachedSettings, defaultMessageViewMode });
}

export function setComposerInputMode(composerInputMode: ComposerInputMode): void {
  if (cachedSettings.composerInputMode === composerInputMode) return;
  persist({ ...cachedSettings, composerInputMode });
}

export function resetPromptSettingsForTests(): void {
  cachedSettings = loadFromStorage();
  for (const listener of listeners) {
    listener();
  }
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function usePromptSettings(): PromptSettings {
  return useSyncExternalStore(subscribe, getPromptSettings, getPromptSettings);
}
