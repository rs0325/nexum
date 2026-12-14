import { useSyncExternalStore } from "react";
import brand from "virtual:nexum-brand";

export interface SoundSettings {
  enabled: boolean;
  /** 音量（`0`〜`1`）。 */
  volume: number;
  onComplete: boolean;
  onAttention: boolean;
  onError: boolean;
  /** ウィンドウにフォーカスがないときだけ鳴らす。 */
  onlyWhenUnfocused: boolean;
}

const STORAGE_KEY = `${brand.cliName}.soundSettings.v1`;

const DEFAULT_SETTINGS: SoundSettings = {
  enabled: true,
  volume: 0.5,
  onComplete: true,
  onAttention: true,
  onError: true,
  onlyWhenUnfocused: false,
};

const BOOLEAN_KEYS = ["enabled", "onComplete", "onAttention", "onError", "onlyWhenUnfocused"] as const;

function getSafeStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage ?? null;
  } catch {
    return null;
  }
}

function clampVolume(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? Math.min(1, Math.max(0, value)) : DEFAULT_SETTINGS.volume;
}

function loadFromStorage(): SoundSettings {
  try {
    const raw = getSafeStorage()?.getItem(STORAGE_KEY);
    const parsed = raw ? (JSON.parse(raw) as Partial<SoundSettings> | null) : null;
    if (!parsed || typeof parsed !== "object") return DEFAULT_SETTINGS;
    const settings = { ...DEFAULT_SETTINGS, volume: clampVolume(parsed.volume ?? DEFAULT_SETTINGS.volume) };
    for (const key of BOOLEAN_KEYS) {
      if (typeof parsed[key] === "boolean") settings[key] = parsed[key];
    }
    return settings;
  } catch {
    return DEFAULT_SETTINGS;
  }
}

const listeners = new Set<() => void>();
let cachedSettings: SoundSettings = loadFromStorage();

export function getSoundSettings(): SoundSettings {
  return cachedSettings;
}

export function updateSoundSettings(patch: Partial<SoundSettings>): void {
  const next = { ...cachedSettings, ...patch };
  next.volume = clampVolume(next.volume);
  if (Object.entries(next).every(([key, value]) => cachedSettings[key as keyof SoundSettings] === value)) return;
  cachedSettings = next;
  try {
    getSafeStorage()?.setItem(STORAGE_KEY, JSON.stringify(next));
  } catch {
    // 容量超過やプライベートモードではメモリ上の設定だけを保つ。
  }
  for (const listener of listeners) listener();
}

export function resetSoundSettingsForTests(): void {
  cachedSettings = loadFromStorage();
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useSoundSettings(): SoundSettings {
  return useSyncExternalStore(subscribe, getSoundSettings, getSoundSettings);
}
