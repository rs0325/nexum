import type { SyntaxLineTokens } from "./highlightBridge";

/**
 * 遅延シンタックスハイライトエンジン境界スタブ（Wave 7 凍結）。
 * Wave 8 (`#181`) で Prism トークナイザ本実装へ差し替える。
 */
export function tokenizeCodeLines(code: string, _language?: string | null): SyntaxLineTokens[] {
  return code.split("\n").map((line) => (line.length > 0 ? [{ text: line, tokenType: null }] : []));
}
