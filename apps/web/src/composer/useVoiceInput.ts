import { useCallback, useEffect, useRef, useState } from "react";
import i18n from "../i18n";

interface SpeechRecognitionAlternativeLike {
  readonly transcript: string;
}

interface SpeechRecognitionResultLike {
  readonly isFinal: boolean;
  readonly length: number;
  readonly [index: number]: SpeechRecognitionAlternativeLike;
}

interface SpeechRecognitionResultListLike {
  readonly length: number;
  readonly [index: number]: SpeechRecognitionResultLike;
}

interface SpeechRecognitionEventLike {
  readonly resultIndex: number;
  readonly results: SpeechRecognitionResultListLike;
}

interface SpeechRecognitionErrorEventLike {
  readonly error: string;
  readonly message?: string;
}

export interface SpeechRecognitionLike {
  lang: string;
  continuous: boolean;
  interimResults: boolean;
  onstart: (() => void) | null;
  onresult: ((event: SpeechRecognitionEventLike) => void) | null;
  onerror: ((event: SpeechRecognitionErrorEventLike) => void) | null;
  onend: (() => void) | null;
  start: () => void;
  stop: () => void;
  abort: () => void;
}

export type SpeechRecognitionConstructor = new () => SpeechRecognitionLike;

declare global {
  interface Window {
    SpeechRecognition?: SpeechRecognitionConstructor;
    webkitSpeechRecognition?: SpeechRecognitionConstructor;
  }
}

export interface UseVoiceInputOptions {
  /** UI 言語（`ja` → `ja-JP`、`en` → `en-US` へ自動マッピング）。 */
  language?: string;
  /** 確定テキストが到着したときのコールバック。 */
  onFinalTranscript?: (transcript: string) => void;
  /** 暫定テキストが更新されたときのコールバック。 */
  onInterimTranscript?: (transcript: string) => void;
}

export interface UseVoiceInputResult {
  supported: boolean;
  listening: boolean;
  interimTranscript: string;
  error: string | null;
  start: () => void;
  stop: () => void;
  toggle: () => void;
}

/** UI 言語コードから Web Speech API の BCP-47 言語タグを決定する。 */
export function resolveSpeechLanguage(language?: string): string {
  const normalized = (language ?? "").trim().toLowerCase();
  if (normalized.startsWith("ja")) return "ja-JP";
  if (normalized.startsWith("en")) return "en-US";
  return normalized || "en-US";
}

function getSpeechRecognitionConstructor(): SpeechRecognitionConstructor | null {
  if (typeof window === "undefined") return null;
  return window.SpeechRecognition ?? window.webkitSpeechRecognition ?? null;
}

function getNativeSpeechBridge(): NexumSpeechBridge | undefined {
  return typeof window === "undefined" ? undefined : window.__NEXUM_SPEECH__;
}

const NATIVE_ERROR_KEYS: Record<NexumSpeechErrorCode | NexumSpeechUnavailableReason, string> = {
  privacy_disabled: "composer.voiceErrorPrivacyDisabled",
  no_microphone: "composer.voiceErrorNoMicrophone",
  no_language_pack: "composer.voiceErrorNoLanguagePack",
  recognizer_unavailable: "composer.voiceErrorRecognizerUnavailable",
  cancelled: "composer.voiceErrorCancelled",
  unsupported_os: "composer.voiceUnsupportedDesktop",
};

const START_FAILED_KEY = "composer.voiceErrorRecognizerUnavailable";

/** 開始失敗の例外は内部の英語文言を表示せず、既知ネイティブコード・中断（`AbortError`）以外は一律の案内文にする。 */
function formatStartError(err: unknown): string {
  const code = typeof err === "string" ? err : err instanceof Error ? err.message : null;
  if (code && Object.prototype.hasOwnProperty.call(NATIVE_ERROR_KEYS, code)) {
    return i18n.t(NATIVE_ERROR_KEYS[code as keyof typeof NATIVE_ERROR_KEYS]);
  }
  return i18n.t((err as { name?: string } | null)?.name === "AbortError" ? NATIVE_ERROR_KEYS.cancelled : START_FAILED_KEY);
}

function nativeErrorMessage(code: NexumSpeechErrorCode | NexumSpeechUnavailableReason): string {
  return i18n.t(NATIVE_ERROR_KEYS[code] ?? START_FAILED_KEY);
}

/** Web Speech API のエラーコードを案内文へ変換する。案内不要（中断・無音）なら `null`。 */
function formatWebVoiceError(code: string): string | null {
  switch (code) {
    case "aborted":
    case "no-speech":
      return null;
    case "not-allowed":
    case "service-not-allowed":
    case "audio-capture":
      return i18n.t("composer.voiceErrorNoMicrophone");
    case "network":
      return i18n.t("composer.voiceErrorNetwork");
    case "language-not-supported":
      return i18n.t("composer.voiceErrorNoLanguagePack");
    default:
      return i18n.t(START_FAILED_KEY);
  }
}

/**
 * ネイティブ音声認識はアプリ全体で 1 セッションのため、最後に開始したフックだけがイベントを受け取る。
 * 所有権を奪われたフックは `release` で録音中表示を解除する。
 */
let nativeOwner: { token: object; release: () => void } | null = null;

/**
 * 音声入力フック。デスクトップシェルがネイティブ音声認識（`window.__NEXUM_SPEECH__`）を注入している場合は
 * それだけを使い、WebView の Web Speech API へは切り替えない。ブリッジのない Web / Remote PWA では
 * ブラウザ標準の Web Speech API を使う。どちらも使えない環境では `supported: false` で安全に非活性化する。
 */
export function useVoiceInput({
  language = "ja",
  onFinalTranscript,
  onInterimTranscript,
}: UseVoiceInputOptions = {}): UseVoiceInputResult {
  const [bridge] = useState(getNativeSpeechBridge);
  const [nativeStatus, setNativeStatus] = useState<NexumSpeechStatus | null>(null);
  const [webSupported] = useState<boolean>(() => !bridge && getSpeechRecognitionConstructor() !== null);
  const [listening, setListening] = useState(false);
  const [interimTranscript, setInterimTranscript] = useState("");
  const [error, setError] = useState<string | null>(null);

  const recognitionRef = useRef<SpeechRecognitionLike | null>(null);
  const ownerToken = useRef<object | null>(null);
  const onFinalRef = useRef(onFinalTranscript);
  const onInterimRef = useRef(onInterimTranscript);

  // 利用不可でも OS 非対応以外（設定・マイク・言語パック）は押下時に案内できるよう有効のままにする。
  const supported = bridge
    ? nativeStatus !== null && (nativeStatus.available || nativeStatus.reason !== "unsupported_os")
    : webSupported;

  useEffect(() => {
    onFinalRef.current = onFinalTranscript;
    onInterimRef.current = onInterimTranscript;
  }, [onFinalTranscript, onInterimTranscript]);

  const clearInterim = useCallback(() => {
    setInterimTranscript("");
    onInterimRef.current?.("");
  }, []);

  useEffect(() => {
    if (!bridge) return;
    const owns = () => nativeOwner !== null && nativeOwner.token === ownerToken.current;
    let disposed = false;
    bridge.status().then(
      (status) => {
        if (!disposed) setNativeStatus(status);
      },
      () => {
        if (!disposed) setNativeStatus({ available: false, backend: "unavailable", reason: "unsupported_os" });
      },
    );
    const unsubscribe = bridge.onEvent((event) => {
      if (disposed || !owns()) return;
      switch (event.kind) {
        case "state":
          setListening(event.listening);
          if (!event.listening) {
            nativeOwner = null;
            clearInterim();
          }
          break;
        case "interim":
          setInterimTranscript(event.text);
          onInterimRef.current?.(event.text);
          break;
        case "final":
          clearInterim();
          if (event.text.trim().length > 0) onFinalRef.current?.(event.text);
          break;
        case "error":
          nativeOwner = null;
          setError(nativeErrorMessage(event.code));
          setListening(false);
          clearInterim();
          break;
      }
    });
    return () => {
      disposed = true;
      unsubscribe();
      if (owns()) {
        nativeOwner = null;
        void bridge.stop().catch(() => {});
      }
    };
  }, [bridge, clearInterim]);

  const detachAndAbort = useCallback((instance: SpeechRecognitionLike | null) => {
    if (!instance) return;
    instance.onstart = null;
    instance.onresult = null;
    instance.onerror = null;
    instance.onend = null;
    try {
      instance.abort();
    } catch {
      // ignore
    }
  }, []);

  const stop = useCallback(() => {
    if (bridge) {
      if (nativeOwner?.token === ownerToken.current) {
        nativeOwner = null;
        void bridge.stop().catch(() => {});
      }
      setListening(false);
      clearInterim();
      return;
    }
    const instance = recognitionRef.current;
    if (!instance) return;
    try {
      instance.stop();
    } catch {
      // 既に停止済みの場合は無視する。
    }
  }, [bridge, clearInterim]);

  const startNative = useCallback(
    (native: NexumSpeechBridge) => {
      if (!nativeStatus?.available) {
        setError(nativeErrorMessage(nativeStatus?.reason ?? "unsupported_os"));
        return;
      }
      // 開始ごとに新しいトークンを発行し、先行セッションの遅延 reject が新しいセッションを止めないようにする。
      const token = {};
      ownerToken.current = token;
      nativeOwner?.release();
      nativeOwner = {
        token,
        release: () => {
          setListening(false);
          clearInterim();
        },
      };
      setError(null);
      setInterimTranscript("");
      setListening(true);
      native.start(resolveSpeechLanguage(language)).catch((err: unknown) => {
        if (nativeOwner?.token !== token) return;
        nativeOwner = null;
        setListening(false);
        setError(formatStartError(err));
      });
    },
    [language, nativeStatus, clearInterim],
  );

  const startWeb = useCallback(() => {
    const Ctor = getSpeechRecognitionConstructor();
    if (!Ctor) {
      setError(i18n.t("composer.voiceUnsupported"));
      return;
    }
    if (recognitionRef.current) {
      const previous = recognitionRef.current;
      recognitionRef.current = null;
      detachAndAbort(previous);
    }

    setError(null);
    setInterimTranscript("");

    const recognition = new Ctor();
    recognition.lang = resolveSpeechLanguage(language);
    recognition.continuous = true;
    recognition.interimResults = true;

    recognition.onstart = () => {
      if (recognitionRef.current !== recognition) return;
      setListening(true);
    };

    recognition.onresult = (event) => {
      if (recognitionRef.current !== recognition) return;
      let finalChunk = "";
      let interimChunk = "";
      for (let i = event.resultIndex; i < event.results.length; i += 1) {
        const result = event.results[i];
        const transcript = result?.[0]?.transcript ?? "";
        if (result?.isFinal) {
          finalChunk += transcript;
        } else {
          interimChunk += transcript;
        }
      }

      setInterimTranscript(interimChunk);
      onInterimRef.current?.(interimChunk);

      if (finalChunk.trim().length > 0) {
        onFinalRef.current?.(finalChunk);
      }
    };

    recognition.onerror = (event) => {
      if (recognitionRef.current !== recognition) return;
      const formatted = formatWebVoiceError(event.error);
      if (formatted) {
        setError(formatted);
      }
      setListening(false);
      setInterimTranscript("");
    };

    recognition.onend = () => {
      if (recognitionRef.current !== recognition) return;
      recognitionRef.current = null;
      setListening(false);
      clearInterim();
    };

    recognitionRef.current = recognition;
    try {
      recognition.start();
      setListening(true);
    } catch (err) {
      recognition.onstart = null;
      recognition.onresult = null;
      recognition.onerror = null;
      recognition.onend = null;
      recognitionRef.current = null;
      setListening(false);
      setError(formatStartError(err));
    }
  }, [language, detachAndAbort, clearInterim]);

  const start = useCallback(() => {
    if (bridge) startNative(bridge);
    else startWeb();
  }, [bridge, startNative, startWeb]);

  const toggle = useCallback(() => {
    if (!supported) return;
    if (listening) {
      stop();
    } else {
      start();
    }
  }, [supported, listening, start, stop]);

  useEffect(() => {
    return () => {
      const instance = recognitionRef.current;
      if (instance) {
        recognitionRef.current = null;
        detachAndAbort(instance);
      }
    };
  }, [detachAndAbort]);

  return {
    supported,
    listening,
    interimTranscript,
    error,
    start,
    stop,
    toggle,
  };
}
