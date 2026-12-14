import { getSoundSettings, type SoundSettings } from "./soundSettingsStore";

export type SoundKind = "complete" | "attention" | "error";

export const SOUND_DEBOUNCE_MS = 600;

interface Note {
  frequency: number;
  /** 再生開始からの秒数。 */
  at: number;
  duration: number;
  type: OscillatorType;
  peak: number;
}

/** 外部音源を持たず、発振器だけで合成する通知音。 */
const NOTES: Record<SoundKind, Note[]> = {
  // E5 → B5 の上昇チャイム
  complete: [
    { frequency: 659.25, at: 0, duration: 0.22, type: "sine", peak: 0.5 },
    { frequency: 987.77, at: 0.12, duration: 0.42, type: "sine", peak: 0.45 },
  ],
  // A5 → E5 の柔らかいベル
  attention: [
    { frequency: 880, at: 0, duration: 0.4, type: "triangle", peak: 0.45 },
    { frequency: 659.25, at: 0.2, duration: 0.55, type: "triangle", peak: 0.4 },
  ],
  // 控えめな低音
  error: [{ frequency: 196, at: 0, duration: 0.45, type: "triangle", peak: 0.45 }],
};

const KIND_SETTING: Record<SoundKind, keyof Pick<SoundSettings, "onComplete" | "onAttention" | "onError">> = {
  complete: "onComplete",
  attention: "onAttention",
  error: "onError",
};

type AudioContextConstructor = new () => AudioContext;

let context: AudioContext | null = null;
const lastPlayedAt = new Map<SoundKind, number>();

function audioContextConstructor(): AudioContextConstructor | undefined {
  if (typeof window === "undefined") return undefined;
  return window.AudioContext ?? (window as { webkitAudioContext?: AudioContextConstructor }).webkitAudioContext;
}

/** `AudioContext` を用意して再開する。Web Audio 未対応・生成失敗なら `null`。 */
function ensureContext(): AudioContext | null {
  try {
    if (!context || context.state === "closed") {
      const Ctor = audioContextConstructor();
      if (!Ctor) return null;
      context = new Ctor();
    }
    if (context.state === "suspended") void context.resume().catch(() => {});
    return context;
  } catch {
    return null;
  }
}

function unlock(): void {
  window.removeEventListener("pointerdown", unlock, true);
  window.removeEventListener("keydown", unlock, true);
  ensureContext();
}

// 自動再生制限を解くため、最初のユーザー操作で AudioContext を生成・再開する。
if (typeof window !== "undefined" && audioContextConstructor()) {
  window.addEventListener("pointerdown", unlock, true);
  window.addEventListener("keydown", unlock, true);
}

function synthesize(kind: SoundKind, volume: number): boolean {
  if (volume <= 0) return false;
  const ctx = ensureContext();
  if (!ctx) return false;
  try {
    const start = ctx.currentTime + 0.01;
    for (const note of NOTES[kind]) {
      const osc = ctx.createOscillator();
      const gain = ctx.createGain();
      const begin = start + note.at;
      const end = begin + note.duration;
      osc.type = note.type;
      osc.frequency.setValueAtTime(note.frequency, begin);
      gain.gain.setValueAtTime(0.0001, begin);
      gain.gain.linearRampToValueAtTime(note.peak * volume, begin + 0.015);
      gain.gain.exponentialRampToValueAtTime(0.0001, end);
      osc.connect(gain).connect(ctx.destination);
      osc.start(begin);
      osc.stop(end + 0.05);
    }
    return true;
  } catch {
    return false;
  }
}

/**
 * 設定に従ってイベントの通知音を鳴らす。同じ種類の音は `SOUND_DEBOUNCE_MS` 以内に重ねない。
 * 鳴らしたときだけ `true` を返す。
 */
export function playNotificationSound(kind: SoundKind): boolean {
  const settings = getSoundSettings();
  if (!settings.enabled || !settings[KIND_SETTING[kind]]) return false;
  if (settings.onlyWhenUnfocused && typeof document !== "undefined" && document.hasFocus()) return false;
  const now = Date.now();
  const last = lastPlayedAt.get(kind);
  if (last !== undefined && now - last < SOUND_DEBOUNCE_MS) return false;
  if (!synthesize(kind, settings.volume)) return false;
  lastPlayedAt.set(kind, now);
  return true;
}

/** 設定画面の試聴。有効・無効の設定とデバウンスに関わらず、現在の音量で鳴らす。 */
export function testPlaySound(kind: SoundKind): boolean {
  return synthesize(kind, getSoundSettings().volume);
}

export function resetSoundSynthForTests(): void {
  context = null;
  lastPlayedAt.clear();
}
