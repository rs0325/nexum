import type PrismType from "prismjs";
import "prismjs/components/prism-core";
// 言語コンポーネントは依存先を先に登録する必要がある（clike → javascript → typescript / jsx → tsx 等）。
import "prismjs/components/prism-clike";
import "prismjs/components/prism-markup";
import "prismjs/components/prism-css";
import "prismjs/components/prism-javascript";
import "prismjs/components/prism-typescript";
import "prismjs/components/prism-jsx";
import "prismjs/components/prism-tsx";
import "prismjs/components/prism-c";
import "prismjs/components/prism-cpp";
import "prismjs/components/prism-rust";
import "prismjs/components/prism-go";
import "prismjs/components/prism-python";
import "prismjs/components/prism-json";
import "prismjs/components/prism-toml";
import "prismjs/components/prism-yaml";
import "prismjs/components/prism-bash";
import "prismjs/components/prism-powershell";
import "prismjs/components/prism-sql";
import "prismjs/components/prism-markdown";
import "prismjs/components/prism-diff";
import "prismjs/components/prism-docker";
import type { SyntaxLineTokens } from "./highlightBridge";

const ENGINE_ID = "nx-prism-syntax-engine";

/** ハイライトを諦めてプレーン行を返す入力上限。 */
export const MAX_HIGHLIGHT_CHARS = 200_000;
export const MAX_HIGHLIGHT_LINES = 5_000;

// prism-core はグローバル `Prism` へ自身を登録し、言語コンポーネントもそれを参照する。
const Prism = (globalThis as unknown as { Prism: typeof PrismType }).Prism;
// 自動 highlightAll（DOM の innerHTML 書換え）を無効化する。予約済みコールバックも実行時に再確認する。
Prism.manual = true;

/** Prism のトークン種別を UI の配色カテゴリ（`.nx-tok-*`）へ集約する。 */
const TOKEN_CATEGORIES: Record<string, string> = {
  keyword: "keyword",
  rule: "keyword",
  atrule: "keyword",
  important: "keyword",
  selector: "keyword",
  title: "keyword",
  string: "string",
  char: "string",
  "template-string": "string",
  "attr-value": "string",
  url: "string",
  regex: "string",
  comment: "comment",
  prolog: "comment",
  doctype: "comment",
  cdata: "comment",
  shebang: "comment",
  function: "function",
  "function-definition": "function",
  macro: "function",
  number: "number",
  boolean: "number",
  constant: "number",
  "class-name": "type",
  builtin: "type",
  type: "type",
  "lifetime-annotation": "type",
  namespace: "type",
  operator: "operator",
  punctuation: "punctuation",
  variable: "variable",
  parameter: "variable",
  property: "property",
  key: "property",
  "attr-name": "property",
  tag: "tag",
  inserted: "inserted",
  deleted: "deleted",
};

function categorize(token: PrismType.Token, inherited: string | null): string | null {
  const direct = TOKEN_CATEGORIES[token.type];
  if (direct) return direct;
  const aliases = typeof token.alias === "string" ? [token.alias] : (token.alias ?? []);
  for (const alias of aliases) {
    const category = TOKEN_CATEGORIES[alias];
    if (category) return category;
  }
  return inherited;
}

function plainLines(code: string): SyntaxLineTokens[] {
  return code.split("\n").map((line) => (line.length > 0 ? [{ text: line, tokenType: null }] : []));
}

/**
 * コードを Prism で字句解析し、行ごとのフラットなトークン列を返す（DOM・`innerHTML` 非依存）。
 * 複数行にまたがるトークンは改行で分割し、各行に同じ種別を付与する。
 * 未知言語・`MAX_HIGHLIGHT_CHARS` / `MAX_HIGHLIGHT_LINES` 超過時は種別なしのプレーン行を返す。
 * @throws 正規化済み言語名に対応する文法が未登録の場合（言語コンポーネントの組込み漏れ）。
 */
export function tokenizeCodeLines(code: string, language?: string | null): SyntaxLineTokens[] {
  if (!language || code.length > MAX_HIGHLIGHT_CHARS) return plainLines(code);
  let lineCount = 1;
  for (let i = code.indexOf("\n"); i >= 0; i = code.indexOf("\n", i + 1)) {
    if (++lineCount > MAX_HIGHLIGHT_LINES) return plainLines(code);
  }

  const grammar = Prism.languages[language];
  if (!grammar) {
    throw new Error(`${ENGINE_ID}: grammar "${language}" is not registered`);
  }

  const lines: SyntaxLineTokens[] = [[]];
  const push = (text: string, tokenType: string | null) => {
    const parts = text.split("\n");
    parts.forEach((part, index) => {
      if (index > 0) lines.push([]);
      if (!part) return;
      const line = lines[lines.length - 1];
      const last = line[line.length - 1];
      if (last?.tokenType === tokenType) last.text += part;
      else line.push({ text: part, tokenType });
    });
  };
  const walk = (stream: PrismType.TokenStream, tokenType: string | null) => {
    if (typeof stream === "string") {
      push(stream, tokenType);
    } else if (Array.isArray(stream)) {
      for (const item of stream) walk(item, tokenType);
    } else {
      walk(stream.content, categorize(stream, tokenType));
    }
  };
  walk(Prism.tokenize(code, grammar), null);
  return lines;
}
