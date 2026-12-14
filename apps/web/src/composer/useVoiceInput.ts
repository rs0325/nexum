import { useCallback, useEffect, useRef, useState } from "react";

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

function formatVoiceError(code: string): string {
  switch (code) {
    case "not-allowed":
    case "service-not-allowed":
      return "マイクへのアクセスが許可されていません";
    case "audio-capture":
      return "利用可能なマイクが見つかりません";
    case "no-speech":
      return "音声が検出されませんでした";
    case "network":
      return "音声認識サービスへの接続に失敗しました";
    case "aborted":
      return "";
    default:
      return code || "音声入力エラーが発生しました";
  }
}

/** Web Speech API による音声入力フック。未対応環境では `supported: false` で安全に非活性化する。 */
export function useVoiceInput({
  language = "ja",
  onFinalTranscript,
  onInterimTranscript,
}: UseVoiceInputOptions = {}): UseVoiceInputResult {
  const [supported] = useState<boolean>(() => getSpeechRecognitionConstructor() !== null);
  const [listening, setListening] = useState(false);
  const [interimTranscript, setInterimTranscript] = useState("");
  const [error, setError] = useState<string | null>(null);

  const recognitionRef = useRef<SpeechRecognitionLike | null>(null);
  const onFinalRef = useRef(onFinalTranscript);
  const onInterimRef = useRef(onInterimTranscript);

  useEffect(() => {
    onFinalRef.current = onFinalTranscript;
    onInterimRef.current = onInterimTranscript;
  }, [onFinalTranscript, onInterimTranscript]);

  const stop = useCallback(() => {
    const instance = recognitionRef.current;
    if (!instance) return;
    try {
      instance.stop();
    } catch {
      // 既に停止済みの場合は無視する。
    }
  }, []);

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

  const start = useCallback(() => {
    const Ctor = getSpeechRecognitionConstructor();
    if (!Ctor) {
      setError("この環境では音声入力を利用できません");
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
      const formatted = formatVoiceError(event.error);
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
      setInterimTranscript("");
      onInterimRef.current?.("");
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
      setError(err instanceof Error ? err.message : String(err));
    }
  }, [language, detachAndAbort]);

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
