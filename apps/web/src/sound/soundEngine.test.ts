import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import brand from "virtual:nexum-brand";
import { getSoundSettings, resetSoundSettingsForTests, updateSoundSettings } from "./soundSettingsStore";
import { SOUND_DEBOUNCE_MS, playNotificationSound, resetSoundSynthForTests, testPlaySound } from "./soundSynth";

const STORAGE_KEY = `${brand.cliName}.soundSettings.v1`;

/** 生成した発振器と音量カーブを記録する最小の AudioContext。 */
class FakeAudioContext {
  static instances: FakeAudioContext[] = [];
  state: AudioContextState = "suspended";
  currentTime = 0;
  destination = {};
  oscillators: { type: string; frequency: number; started: number; stopped: number }[] = [];
  peaks: number[] = [];
  resume = vi.fn(async () => {
    this.state = "running";
  });

  constructor() {
    FakeAudioContext.instances.push(this);
  }

  createOscillator() {
    const record = { type: "", frequency: 0, started: 0, stopped: 0 };
    this.oscillators.push(record);
    return {
      set type(value: string) {
        record.type = value;
      },
      frequency: { setValueAtTime: (value: number) => void (record.frequency = value) },
      connect: (node: unknown) => node,
      start: (at: number) => void (record.started = at),
      stop: (at: number) => void (record.stopped = at),
    };
  }

  createGain() {
    const peaks = this.peaks;
    return {
      gain: {
        setValueAtTime: () => {},
        linearRampToValueAtTime: (value: number) => void peaks.push(value),
        exponentialRampToValueAtTime: () => {},
      },
      connect: (node: unknown) => node,
    };
  }
}

describe("soundSettingsStore", () => {
  afterEach(() => {
    localStorage.clear();
    resetSoundSettingsForTests();
  });

  it("既定値は有効・音量 0.5・全イベント ON・フォーカス中も鳴らす", () => {
    expect(getSoundSettings()).toEqual({
      enabled: true,
      volume: 0.5,
      onComplete: true,
      onAttention: true,
      onError: true,
      onlyWhenUnfocused: false,
    });
  });

  it("変更を localStorage へ保存し、音量を 0〜1 に丸め、同値の更新では参照を保つ", () => {
    const before = getSoundSettings();
    updateSoundSettings({ volume: 0.5 });
    expect(getSoundSettings()).toBe(before);

    updateSoundSettings({ volume: 4, onError: false });
    expect(getSoundSettings()).toMatchObject({ volume: 1, onError: false });
    expect(JSON.parse(localStorage.getItem(STORAGE_KEY)!)).toMatchObject({ volume: 1, onError: false });
  });

  it("保存値の不正な型は既定値へ戻し、壊れた JSON でも落ちない", () => {
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ enabled: "yes", volume: -3, onlyWhenUnfocused: true }));
    resetSoundSettingsForTests();
    expect(getSoundSettings()).toMatchObject({ enabled: true, volume: 0, onlyWhenUnfocused: true });

    localStorage.setItem(STORAGE_KEY, "{");
    resetSoundSettingsForTests();
    expect(getSoundSettings().volume).toBe(0.5);
  });
});

describe("soundSynth", () => {
  beforeEach(() => {
    FakeAudioContext.instances = [];
    resetSoundSynthForTests();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    localStorage.clear();
    resetSoundSettingsForTests();
  });

  it("Web Audio 未対応の環境では何もせず false を返す", () => {
    vi.stubGlobal("AudioContext", undefined);
    expect(playNotificationSound("complete")).toBe(false);
    expect(testPlaySound("error")).toBe(false);
  });

  it("3 種の通知音を外部音源なしで合成し、停止中の AudioContext を再開する", () => {
    vi.stubGlobal("AudioContext", FakeAudioContext);
    expect(playNotificationSound("complete")).toBe(true);
    expect(playNotificationSound("attention")).toBe(true);
    expect(playNotificationSound("error")).toBe(true);
    const [ctx] = FakeAudioContext.instances;
    expect(FakeAudioContext.instances).toHaveLength(1);
    expect(ctx.resume).toHaveBeenCalled();
    // complete は上昇 2 音、attention は 2 音、error は低音 1 音。
    const freqs = ctx.oscillators.map((o) => o.frequency);
    expect(freqs[1]).toBeGreaterThan(freqs[0]);
    expect(ctx.oscillators).toHaveLength(5);
    expect(freqs[4]).toBeLessThan(300);
    expect(ctx.oscillators.every((o) => o.stopped > o.started)).toBe(true);
    expect(Math.max(...ctx.peaks)).toBeLessThanOrEqual(0.5 * 0.5);
  });

  it("同じ種類の音は 600ms 以内に重ねず、時間が経てば再び鳴らす", () => {
    vi.useFakeTimers();
    vi.stubGlobal("AudioContext", FakeAudioContext);
    expect(playNotificationSound("complete")).toBe(true);
    expect(playNotificationSound("complete")).toBe(false);
    expect(playNotificationSound("error")).toBe(true);
    vi.advanceTimersByTime(SOUND_DEBOUNCE_MS);
    expect(playNotificationSound("complete")).toBe(true);
  });

  it("マスター OFF・イベント別 OFF・フォーカス中のみ抑止の設定に従い、テスト再生は設定に関わらず鳴らす", () => {
    vi.stubGlobal("AudioContext", FakeAudioContext);
    updateSoundSettings({ enabled: false });
    expect(playNotificationSound("complete")).toBe(false);
    expect(testPlaySound("complete")).toBe(true);

    updateSoundSettings({ enabled: true, onAttention: false });
    expect(playNotificationSound("attention")).toBe(false);

    updateSoundSettings({ onlyWhenUnfocused: true });
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
    expect(playNotificationSound("error")).toBe(false);
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    expect(playNotificationSound("error")).toBe(true);
  });

  it("音量 0 では合成しない", () => {
    vi.stubGlobal("AudioContext", FakeAudioContext);
    updateSoundSettings({ volume: 0 });
    expect(playNotificationSound("complete")).toBe(false);
    expect(FakeAudioContext.instances).toHaveLength(0);
  });
});
