import { isAsciiWord, splitProtectedSpans } from "./annotator";
import { normalizeTermKey, type ConversationExtractionPattern, type ExtractedConversationTerm } from "./types";

/** 1 パートで走査する最大文字数。超過分は定義抽出の対象外とする。 */
export const MAX_EXTRACTION_CHARS = 64 * 1024;

const ACRONYM = /^[A-Z][A-Z0-9/._-]{0,8}[A-Z0-9]$/;
const FUNCTION_WORDS = new Set(["of", "to", "for", "and", "in", "on", "the", "by", "or", "with", "at"]);
const META_NOTES = new Set([
  "任意", "必須", "既定", "仮", "旧", "新", "推奨", "非推奨",
  "optional", "required", "default", "deprecated", "wip", "todo",
]);
const LINE_RESERVED = new Set([
  "HTTP", "HTTPS", "WS", "WSS", "FILE", "ERROR", "WARN", "WARNING", "INFO", "DEBUG", "TRACE", "NOTE", "TODO", "FIXME",
]);
// パターン C で括弧の直前に来ても略語定義とみなさない予約語・機能語。
const BEFORE_BRACKET_RESERVED = new Set([...LINE_RESERVED, "IF", "FOR", "THE", "AND", "OR", "NOT", "ELSE", "WHILE", "SEE"]);
const LINE_SEPARATORS = new Set([":", "：", "=", "＝", "—", "–"]);
const NUMERIC_NOTE = /^[vV]?[0-9][0-9.,]*%?$/;

const isAcronymChar = (ch: string): boolean =>
  (ch >= "A" && ch <= "Z") || (ch >= "0" && ch <= "9") || ch === "/" || ch === "." || ch === "_" || ch === "-";
const isAsciiLetter = (ch: string): boolean => (ch >= "A" && ch <= "Z") || (ch >= "a" && ch <= "z");
const isDigit = (ch: string): boolean => ch >= "0" && ch <= "9";
const isSpace = (ch: string): boolean => ch === " " || ch === "\t" || ch === "　";
const isHiragana = (ch: string): boolean => ch >= "ぁ" && ch <= "ゟ";
const isKatakana = (ch: string): boolean =>
  (ch >= "゠" && ch <= "ヿ" && ch !== "・" && ch !== "ー") || (ch >= "ｦ" && ch <= "ﾟ");
const isKanji = (ch: string): boolean => (ch >= "一" && ch <= "鿿") || (ch >= "㐀" && ch <= "䶿") || ch === "々";
const isJaNounChar = (ch: string): boolean =>
  isKanji(ch) || isKatakana(ch) || ch === "・" || ch === "ー" || isAsciiWord(ch);

const isBracketBreak = (ch: string): boolean => ch === "\n" || ch === "(" || ch === "（";
const closerFor = (open: string): string => (open === "(" ? ")" : "）");

interface WordToken {
  text: string;
  start: number;
}

/**
 * 頭字語の英大文字が、直前の英単語列の頭文字（機能語は一致したときだけ消費）と内部大文字に先頭から順に
 * 一致する最短の語列を探す。頭字語の数字（`C1` の `1` など）の分だけ、大文字始まりの内容語で前方へ広げた開始語を返す。
 * `firstIsSentenceStart` のとき先頭語は文頭の大文字にすぎないため（`Check Coverage (C1)` の `Check`）広げる対象にしない。
 */
function expansionStart(words: WordToken[], acronym: string, firstIsSentenceStart: boolean): number {
  const letters = [...acronym].filter((ch) => ch >= "A" && ch <= "Z");
  const digits = [...acronym].filter(isDigit).length;
  const isFunctionWord = (w: number) => FUNCTION_WORDS.has(words[w].text.toLowerCase());
  for (let s = words.length - 1; s >= 0; s -= 1) {
    if (isFunctionWord(s)) continue;
    let k = 0;
    let initials = 0;
    let ok = true;
    for (let w = s; w < words.length && ok; w += 1) {
      const word = words[w].text;
      const initial = word[0].toUpperCase();
      if (isFunctionWord(w)) {
        if (initial === letters[k]) {
          k += 1;
          initials += 1;
        }
        continue;
      }
      ok = initial === letters[k];
      k += 1;
      initials += 1;
      for (let c = 1; c < word.length && k < letters.length; c += 1) {
        if (word[c] === letters[k]) k += 1;
      }
    }
    if (!ok || k !== letters.length) continue;
    const minStart = firstIsSentenceStart ? 1 : 0;
    let start = s;
    while (
      start > minStart &&
      words.length - start < initials + digits &&
      /^[A-Z]/.test(words[start - 1].text) &&
      !isFunctionWord(start - 1)
    ) {
      start -= 1;
    }
    return start;
  }
  return -1;
}

const isSentenceStart = (text: string, from: number, at: number): boolean => {
  let p = at;
  while (p > from && isSpace(text[p - 1])) p -= 1;
  const prev = text[p - 1];
  return p === from || prev === "\n" || prev === "." || prev === "!" || prev === "?" || prev === "。" || prev === "！" || prev === "？";
};

/** パターン A: 開き括弧の直前（最大 120 文字）の英単語列を頭文字照合し、展開形を返す。 */
function patternA(text: string, from: number, bracket: number, acronym: string): string | null {
  const maxWords = [...acronym].filter((ch) => ch >= "A" && ch <= "Z").length + 3;
  const limit = Math.max(from, bracket - 120);
  const words: WordToken[] = [];
  let p = bracket;
  while (p > limit && isSpace(text[p - 1])) p -= 1;
  const end = p;
  while (p > limit && words.length < maxWords) {
    let q = p;
    while (q > limit && (isAsciiLetter(text[q - 1]) || isDigit(text[q - 1]))) q -= 1;
    if (q === p || !isAsciiLetter(text[q])) break;
    words.unshift({ text: text.slice(q, p), start: q });
    p = q;
    const sep = text[p - 1];
    if (p - 1 > limit && (sep === " " || sep === "-" || sep === "/")) p -= 1;
    else break;
  }
  if (words.length === 0) return null;
  const start = expansionStart(words, acronym, isSentenceStart(text, from, words[0].start));
  return start < 0 ? null : text.slice(words[start].start, end);
}

/** パターン B: 開き括弧の直前の漢字・カタカナ等の連続区間（2〜24 文字）を名詞句として返す。 */
function patternB(text: string, from: number, bracketEnd: number): string | null {
  let end = bracketEnd;
  while (end > from && isSpace(text[end - 1])) end -= 1;
  if (end === from || isHiragana(text[end - 1])) return null;
  let start = end;
  while (start > from && end - start <= 24 && isJaNounChar(text[start - 1])) start -= 1;
  const phrase = text.slice(start, end);
  if (phrase.length < 2 || phrase.length > 24) return null;
  if (![...phrase].some((ch) => isKanji(ch) || isKatakana(ch))) return null;
  return phrase;
}

/** 開き括弧の直前に境界を満たす頭字語があれば返す（ASCII 括弧は空白 1 個を挟んでもよい）。 */
function acronymBefore(text: string, from: number, bracket: number): string | null {
  let end = bracket;
  if (text[bracket] === "(" && end > from && text[end - 1] === " ") end -= 1;
  let start = end;
  while (start > from && end - start < 10 && isAcronymChar(text[start - 1])) start -= 1;
  if (start > from && (isAsciiWord(text[start - 1]) || isAcronymChar(text[start - 1]))) return null;
  const token = text.slice(start, end);
  return ACRONYM.test(token) && !BEFORE_BRACKET_RESERVED.has(token) ? token : null;
}

function isMetaNote(inner: string): boolean {
  const lower = inner.toLowerCase();
  return (
    NUMERIC_NOTE.test(inner) ||
    META_NOTES.has(lower) ||
    inner.startsWith("例:") ||
    inner.startsWith("例：") ||
    inner.startsWith("※") ||
    lower.startsWith("e.g.") ||
    inner.includes("。")
  );
}

/** パターン D: 行頭（箇条書き記号は読み飛ばす）の `ACRONYM: 説明` を解析する。 */
function patternD(line: string): [string, string] | null {
  if (line.trim().length > 160) return null;
  let p = 0;
  while (isSpace(line[p] ?? "")) p += 1;
  if (line[p] === "-" || line[p] === "*" || line[p] === "•" || line[p] === "+") p += 1;
  else if (isDigit(line[p] ?? "")) {
    let q = p;
    while (isDigit(line[q] ?? "")) q += 1;
    if (line[q] === "." || line[q] === ")") p = q + 1;
  }
  while (isSpace(line[p] ?? "")) p += 1;
  const start = p;
  while (p < line.length && p - start < 10 && isAcronymChar(line[p])) p += 1;
  const token = line.slice(start, p);
  if (!ACRONYM.test(token) || LINE_RESERVED.has(token)) return null;
  if (p < line.length && isAsciiWord(line[p])) return null;
  while (isSpace(line[p] ?? "")) p += 1;
  if (!LINE_SEPARATORS.has(line[p] ?? "")) return null;
  const description = line.slice(p + 1).trim();
  if (description.length < 2 || description.length > 100) return null;
  return [token, description];
}

/**
 * 会話テキストから明示的な略語定義（パターン A〜D）を抽出する。保護スパン（コード・URL・タグ）は対象外で、
 * 文字インデックス走査だけで処理するため入力長に対して線形時間で終わる。同じ用語・定義の組は 1 件にまとめる。
 */
export function extractConversationTerms(text: string): ExtractedConversationTerm[] {
  const source = text.length > MAX_EXTRACTION_CHARS ? text.slice(0, MAX_EXTRACTION_CHARS) : text;
  const results: ExtractedConversationTerm[] = [];
  const seen = new Set<string>();
  const add = (term: string, definition: string, pattern: ConversationExtractionPattern) => {
    const termKey = normalizeTermKey(term);
    const dedupeKey = `${termKey}\u0000${definition}`;
    if (seen.has(dedupeKey)) return;
    seen.add(dedupeKey);
    results.push({ term, termKey, definition, pattern });
  };

  for (const span of splitProtectedSpans(source)) {
    if (span.kind === "protected") continue;
    const from = span.start;
    const to = span.start + span.text.length;
    for (let i = from; i < to; i += 1) {
      const ch = source[i];
      if (ch === "\n" || i === from) {
        const lineStart = ch === "\n" ? i + 1 : i;
        if (lineStart === 0 || source[lineStart - 1] === "\n") {
          const nl = source.indexOf("\n", lineStart);
          const parsed = patternD(source.slice(lineStart, nl < 0 || nl > to ? to : nl));
          if (parsed) add(parsed[0], parsed[1], "D");
        }
      }
      if (ch !== "(" && ch !== "（") continue;
      const closer = closerFor(ch);
      let close = i + 1;
      // 次の開き括弧・改行で打ち切ることで、各文字を走査する括弧が高々 1 個になり全体が線形に収まる。
      while (close < to && close - i <= 61 && source[close] !== closer && !isBracketBreak(source[close])) close += 1;
      if (source[close] !== closer) continue;
      const inner = source.slice(i + 1, close).trim();
      if (ACRONYM.test(inner)) {
        let before = i;
        while (before > from && isSpace(source[before - 1])) before -= 1;
        const japanese = before > from && source.charCodeAt(before - 1) > 0x7f;
        // 英語展開形が成立しなければ、`非同期RPC (ARPC)` のような英字混じりの日本語名詞句として扱う。
        const expansion = japanese ? null : patternA(source, from, i, inner);
        const phrase = expansion ? null : patternB(source, from, i);
        if (expansion) add(inner, expansion, "A");
        else if (phrase) add(inner, phrase, "B");
        continue;
      }
      if (inner.length < 2 || inner.length > 60 || isMetaNote(inner)) continue;
      const acronym = acronymBefore(source, from, i);
      if (acronym) add(acronym, inner, "C");
    }
  }
  return results;
}
