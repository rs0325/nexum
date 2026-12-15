import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import { useVoiceInput, type SpeechRecognitionLike } from "./useVoiceInput";

const PRIVACY_MESSAGE = "Windows 設定で音声認識を有効にするか、Win + H キーの音声入力をご利用ください。";
const START_FAILED_MESSAGE = "音声認識を開始できませんでした。OS の音声入力機能をお試しください。";

function installBridge(status: NexumSpeechStatus, start: (lang?: string) => Promise<void> = async () => {}) {
  const listeners: ((event: NexumSpeechEvent) => void)[] = [];
  const bridge = {
    status: vi.fn(async () => status),
    start: vi.fn(start),
    stop: vi.fn(async () => {}),
    onEvent: vi.fn((cb: (event: NexumSpeechEvent) => void) => {
      listeners.push(cb);
      return () => listeners.splice(listeners.indexOf(cb), 1);
    }),
  } satisfies NexumSpeechBridge;
  window.__NEXUM_SPEECH__ = bridge;
  window.__NEXUM_TRIGGER_SPEECH_EVENT__ = (event) => {
    for (const listener of [...listeners]) listener(event);
  };
  const emit = (event: NexumSpeechEvent) => act(() => window.__NEXUM_TRIGGER_SPEECH_EVENT__!(event));
  return { bridge, listeners, emit };
}

class FakeRecognition implements SpeechRecognitionLike {
  static created = 0;
  static throwOnStart: Error | null = null;
  static latest: FakeRecognition | null = null;
  lang = "";
  continuous = false;
  interimResults = false;
  onstart: (() => void) | null = null;
  onresult: SpeechRecognitionLike["onresult"] = null;
  onerror: SpeechRecognitionLike["onerror"] = null;
  onend: (() => void) | null = null;
  constructor() {
    FakeRecognition.created += 1;
    FakeRecognition.latest = this;
  }
  start() {
    if (FakeRecognition.throwOnStart) throw FakeRecognition.throwOnStart;
  }
  stop() {}
  abort() {}
}

afterEach(() => {
  cleanup();
  delete window.__NEXUM_SPEECH__;
  delete window.__NEXUM_TRIGGER_SPEECH_EVENT__;
  delete window.webkitSpeechRecognition;
  FakeRecognition.created = 0;
  FakeRecognition.throwOnStart = null;
  FakeRecognition.latest = null;
});

describe("useVoiceInput（デスクトップネイティブ音声認識）", () => {
  it("利用可能ならネイティブで開始し、WebView の Web Speech API は一切使わない", async () => {
    window.webkitSpeechRecognition = FakeRecognition;
    const { bridge, listeners, emit } = installBridge({ available: true, backend: "windows_winrt" });
    const onFinal = vi.fn();
    const onInterim = vi.fn();
    const { result, unmount } = renderHook(() =>
      useVoiceInput({ language: "ja", onFinalTranscript: onFinal, onInterimTranscript: onInterim }),
    );
    expect(result.current.supported).toBe(false);
    await waitFor(() => expect(result.current.supported).toBe(true));

    act(() => result.current.toggle());
    expect(bridge.start).toHaveBeenCalledWith("ja-JP");
    expect(result.current.listening).toBe(true);
    expect(FakeRecognition.created).toBe(0);

    emit({ kind: "state", listening: true });
    emit({ kind: "interim", text: "こんに" });
    expect(result.current.interimTranscript).toBe("こんに");
    expect(onInterim).toHaveBeenLastCalledWith("こんに");
    emit({ kind: "final", text: "こんにちは" });
    expect(onFinal).toHaveBeenCalledWith("こんにちは");
    expect(result.current.interimTranscript).toBe("");

    act(() => result.current.toggle());
    expect(bridge.stop).toHaveBeenCalledTimes(1);
    expect(result.current.listening).toBe(false);

    act(() => result.current.start());
    unmount();
    expect(listeners).toHaveLength(0);
    expect(bridge.stop).toHaveBeenCalledTimes(2);
  });

  it("OS 非対応（macOS / Linux）では supported=false とし、接続を試みない", async () => {
    window.webkitSpeechRecognition = FakeRecognition;
    const { bridge } = installBridge({ available: false, backend: "unavailable", reason: "unsupported_os" });
    const { result } = renderHook(() => useVoiceInput());
    await waitFor(() => expect(bridge.status).toHaveBeenCalled());
    await act(async () => {});
    expect(result.current.supported).toBe(false);
    act(() => result.current.toggle());
    expect(bridge.start).not.toHaveBeenCalled();
    expect(FakeRecognition.created).toBe(0);
  });

  it("プライバシー設定で無効な場合は開始せず Win + H の案内を表示する", async () => {
    const { bridge } = installBridge({ available: false, backend: "unavailable", reason: "privacy_disabled" });
    const { result } = renderHook(() => useVoiceInput());
    await waitFor(() => expect(result.current.supported).toBe(true));
    act(() => result.current.toggle());
    expect(bridge.start).not.toHaveBeenCalled();
    expect(result.current.error).toBe(PRIVACY_MESSAGE);
    expect(result.current.listening).toBe(false);
  });

  it("構造化エラーは案内文へ変換し、開始失敗の生メッセージ・HRESULT を表示しない", async () => {
    const { emit } = installBridge({ available: true, backend: "windows_winrt" });
    const { result } = renderHook(() => useVoiceInput());
    await waitFor(() => expect(result.current.supported).toBe(true));
    act(() => result.current.start());
    emit({ kind: "error", code: "privacy_disabled" });
    expect(result.current.error).toBe(PRIVACY_MESSAGE);
    expect(result.current.listening).toBe(false);

    cleanup();
    installBridge({ available: true, backend: "windows_winrt" }, async () => {
      throw new Error("HRESULT 0x80045509: SPERR_SPEECH_PRIVACY_POLICY_NOT_ACCEPTED");
    });
    const failing = renderHook(() => useVoiceInput());
    await waitFor(() => expect(failing.result.current.supported).toBe(true));
    await act(async () => failing.result.current.start());
    expect(failing.result.current.error).toBe(START_FAILED_MESSAGE);
    expect(failing.result.current.listening).toBe(false);
  });

  it("複数のコンポーザでは最後に開始したフックだけが認識結果を受け取る", async () => {
    const { emit } = installBridge({ available: true, backend: "windows_winrt" });
    const firstFinal = vi.fn();
    const secondFinal = vi.fn();
    const first = renderHook(() => useVoiceInput({ onFinalTranscript: firstFinal }));
    const second = renderHook(() => useVoiceInput({ onFinalTranscript: secondFinal }));
    await waitFor(() => expect(second.result.current.supported).toBe(true));
    act(() => first.result.current.start());
    act(() => second.result.current.start());
    emit({ kind: "final", text: "二番目" });
    expect(firstFinal).not.toHaveBeenCalled();
    expect(secondFinal).toHaveBeenCalledWith("二番目");
  });

  it("別ペインに所有権を奪われたフックは停止表示になり、再度開始できる", async () => {
    const { bridge, emit } = installBridge({ available: true, backend: "windows_winrt" });
    const firstFinal = vi.fn();
    const first = renderHook(() => useVoiceInput({ onFinalTranscript: firstFinal }));
    const second = renderHook(() => useVoiceInput());
    await waitFor(() => expect(second.result.current.supported).toBe(true));
    act(() => first.result.current.toggle());
    act(() => second.result.current.toggle());
    expect(first.result.current.listening).toBe(false);
    expect(second.result.current.listening).toBe(true);

    act(() => first.result.current.toggle());
    expect(bridge.start).toHaveBeenCalledTimes(3);
    expect(first.result.current.listening).toBe(true);
    expect(second.result.current.listening).toBe(false);
    emit({ kind: "final", text: "一番目" });
    expect(firstFinal).toHaveBeenCalledWith("一番目");

    act(() => first.result.current.toggle());
    expect(first.result.current.listening).toBe(false);
    expect(bridge.stop).toHaveBeenCalledTimes(1);
  });

  it("開始・停止・開始の連打で先行セッションの遅延失敗が新しいセッションを止めない", async () => {
    const rejects: ((err: unknown) => void)[] = [];
    const { bridge, emit } = installBridge(
      { available: true, backend: "windows_winrt" },
      () => new Promise<void>((_, reject) => rejects.push(reject)),
    );
    const onFinal = vi.fn();
    const { result } = renderHook(() => useVoiceInput({ onFinalTranscript: onFinal }));
    await waitFor(() => expect(result.current.supported).toBe(true));
    act(() => result.current.start());
    act(() => result.current.stop());
    act(() => result.current.start());
    await act(async () => rejects[0](new Error("previous session failed")));
    expect(result.current.listening).toBe(true);
    expect(result.current.error).toBeNull();
    expect(bridge.stop).toHaveBeenCalledTimes(1);
    emit({ kind: "final", text: "継続" });
    expect(onFinal).toHaveBeenCalledWith("継続");
  });

  it("開始失敗の短い英語例外は表示せず、中断だけキャンセルとして案内する", async () => {
    let failure: unknown = new Error("Command speech_start not found");
    installBridge({ available: true, backend: "windows_winrt" }, async () => {
      throw failure;
    });
    const { result } = renderHook(() => useVoiceInput());
    await waitFor(() => expect(result.current.supported).toBe(true));
    await act(async () => result.current.start());
    expect(result.current.error).toBe(START_FAILED_MESSAGE);

    failure = new DOMException("The operation was aborted.", "AbortError");
    await act(async () => result.current.start());
    expect(result.current.error).toBe("音声入力がキャンセルされました。");
  });
});

describe("useVoiceInput（Web / Remote PWA）", () => {
  it("ブリッジがない環境だけ Web Speech API を使い、エラーを翻訳済み案内文で表示する", () => {
    window.webkitSpeechRecognition = FakeRecognition;
    const { result } = renderHook(() => useVoiceInput({ language: "en" }));
    expect(result.current.supported).toBe(true);
    act(() => result.current.start());
    expect(FakeRecognition.latest!.lang).toBe("en-US");
    act(() => FakeRecognition.latest!.onerror?.({ error: "network" }));
    expect(result.current.error).toBe("音声認識サービスに接続できませんでした。");
    act(() => result.current.start());
    act(() => FakeRecognition.latest!.onerror?.({ error: "aborted" }));
    expect(result.current.error).toBeNull();

    FakeRecognition.throwOnStart = new Error("InvalidStateError at C:\\internal\\speech.js:1:1");
    act(() => result.current.start());
    expect(result.current.error).toBe(START_FAILED_MESSAGE);

    FakeRecognition.throwOnStart = new Error("Failed to execute 'start' on 'SpeechRecognition'");
    act(() => result.current.start());
    expect(result.current.error).toBe(START_FAILED_MESSAGE);
  });
});
