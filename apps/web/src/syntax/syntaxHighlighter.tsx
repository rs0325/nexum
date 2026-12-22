import { Fragment, useCallback, useEffect, useState } from "react";
import { normalizeSyntaxLanguage, tokenizeCodeLinesAsync, type SyntaxLineTokens } from "./highlightBridge";
import "./syntax.css";

interface HighlightState {
  code: string;
  language: string;
  lines: SyntaxLineTokens[];
}

const MAX_HIGHLIGHT_CHARS = 200_000;
const MAX_HIGHLIGHT_LINES = 5_000;

function exceedsHighlightLimit(code: string): boolean {
  if (code.length === 0 || code.length > MAX_HIGHLIGHT_CHARS) return true;
  let lines = 1;
  for (let index = 0; index < code.length; index += 1) {
    if (code.charCodeAt(index) === 10) {
      lines += 1;
      if (lines > MAX_HIGHLIGHT_LINES) return true;
    }
  }
  return false;
}

/**
 * `code` を遅延チャンクの Prism エンジンで行単位にトークン化する。
 * 解析完了まで・未知言語・空文字/上限超過・解析失敗時は `null` を返し、呼び出し側はプレーンテキストを描画する。
 * `code` / `language` 切替やアンマウント後に届いた古い結果は破棄する。
 */
export function useHighlightedLines(code: string, language?: string | null): SyntaxLineTokens[] | null {
  const normalized = normalizeSyntaxLanguage(language);
  const skip = !normalized || exceedsHighlightLimit(code);
  const [state, setState] = useState<HighlightState | null>(null);

  useEffect(() => {
    if (skip || !normalized) return;
    let active = true;
    tokenizeCodeLinesAsync(code, normalized).then(
      (lines) => active && setState({ code, language: normalized, lines }),
      () => active && setState(null),
    );
    return () => {
      active = false;
    };
  }, [code, normalized, skip]);

  return !skip && state && state.code === code && state.language === normalized ? state.lines : null;
}

/** 1 行分のトークン列を `<span class="nx-tok-*">` として描画する。 */
export function HighlightedLine({ tokens }: { tokens: SyntaxLineTokens }) {
  return (
    <>
      {tokens.map((token, index) =>
        token.tokenType ? (
          <span key={index} className={`nx-tok-${token.tokenType}`}>
            {token.text}
          </span>
        ) : (
          token.text
        ),
      )}
    </>
  );
}

/** 初めて表示領域に近づいた時点で監視を終え、以後は読み込み済みの内容を維持する。 */
export function useNearViewport() {
  const [ready, setReady] = useState(() => typeof IntersectionObserver === "undefined");
  const observe = useCallback((node: HTMLElement | null) => {
    if (!node || ready) return;
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) {
        observer.disconnect();
        setReady(true);
      }
    }, { rootMargin: "200px" });
    observer.observe(node);
    return () => observer.disconnect();
  }, [ready]);
  return [observe, ready] as const;
}

export function HighlightedCodeBlock({
  code, language, running = false,
}: { code: string; language?: string | null; running?: boolean }) {
  const [observe, ready] = useNearViewport();
  const lines = useHighlightedLines(code, ready && !running ? language : null);
  return (
    <code ref={observe} className="nx-syntax" data-highlighted={lines ? "true" : undefined}>
      {lines
        ? lines.map((tokens, index) => (
            <Fragment key={index}>
              {index > 0 && "\n"}
              <HighlightedLine tokens={tokens} />
            </Fragment>
          ))
        : code}
    </code>
  );
}
