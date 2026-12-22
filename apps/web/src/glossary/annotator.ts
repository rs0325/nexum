import { normalizeTermKey, type GlossarySegment, type ProtectedSpan } from "./types";

export const MAX_ANNOTATIONS_PER_PART = 160;

const URL_SCHEMES = ["https://", "http://", "wss://", "ws://", "file://", "ssh://"];
const URL_TERMINATORS = new Set(["）", "」", "』", "】", "、", "。"]);

// 未登録略語候補から外す一般語・予約語・単位。
const CANDIDATE_STOP_WORDS = new Set([
  "OK", "NG", "ID", "UI", "UX", "OS", "PC", "NO", "ON", "OFF", "OR", "IF", "IS", "IT", "IN", "OF", "TO", "AT", "BY",
  "AS", "BE", "DO", "GO", "UP", "AN", "WE", "US", "AM", "PM", "AND", "NOT", "FOR", "THE", "ALL", "ANY",
  "NEW", "OLD", "MAX", "MIN", "GET", "PUT", "POST", "HEAD", "ADD", "SET", "RUN", "OUT", "TOP",
  "DOWN", "LEFT", "RIGHT", "OPEN", "CLOSE", "START", "STOP", "END", "AUTO", "FULL", "HIGH", "LOW",
  "DARK", "LIGHT", "MAIN", "NEXT", "PREV", "BACK", "SKIP", "WAIT", "EXIT", "STEP", "WAVE", "MODE",
  "VIEW", "TAB", "PANE", "FILE", "PATH", "LINE", "TEXT", "CODE", "DATA", "LIST", "ITEM", "NODE",
  "EDGE", "RAW", "EDIT", "SAVE", "LOAD", "SEND", "COPY",
  "TODO", "NOTE", "WARN", "INFO", "PASS", "FAIL",
  "TRUE", "FALSE", "NULL", "NONE", "SELF", "TYPE", "KB", "MB", "GB", "TB", "MS", "PX", "YES", "ERROR",
  "DEBUG", "TRACE", "FIXME", "DONE", "WITH", "THIS", "THAT", "FROM", "BUT", "ARE", "WAS", "HAS", "CAN",
]);

const UNREGISTERED_CANDIDATE = /^[A-Z][A-Z0-9]{1,5}$/;
const UPPER_ACRONYM_TOKEN = /^[A-Z][A-Z0-9]*$/;

export const isAsciiWord = (ch: string): boolean => {
  const c = ch.charCodeAt(0);
  return (c >= 48 && c <= 57) || (c >= 65 && c <= 90) || (c >= 97 && c <= 122) || c === 95;
};

const isLineStart = (text: string, i: number): boolean => i === 0 || text[i - 1] === "\n";

const lineEnd = (text: string, from: number): number => {
  const nl = text.indexOf("\n", from);
  return nl < 0 ? text.length : nl;
};

/**
 * 行頭（最大 3 空白インデント）が 3 文字以上の `` ` `` / `~` の並びなら `[フェンス文字, 長さ]` を返す。
 * CommonMark に従い、バッククォートのフェンスは同じ行の残り（info string）に `` ` `` を含まない。
 */
function readFence(text: string, i: number): [string, number] | null {
  let p = i;
  while (p - i < 3 && text[p] === " ") p += 1;
  const ch = text[p];
  if (ch !== "`" && ch !== "~") return null;
  let q = p;
  while (text[q] === ch) q += 1;
  if (q - p < 3) return null;
  if (ch === "`") {
    const tick = text.indexOf("`", q);
    if (tick >= 0 && tick < lineEnd(text, q)) return null;
  }
  return [ch, q - p];
}

/** 開始フェンス行の次の行から閉じフェンス行末までを探す。未閉じ（ストリーミング中）はテキスト末尾まで。 */
function fenceEnd(text: string, openLineEnd: number, ch: string, length: number): number {
  let line = openLineEnd + 1;
  while (line < text.length) {
    const end = lineEnd(text, line);
    const fence = readFence(text, line);
    if (fence && fence[0] === ch && fence[1] >= length) {
      let p = line;
      while (text[p] === " ") p += 1;
      p += fence[1];
      while (p < end && (text[p] === " " || text[p] === "\t" || text[p] === "\r")) p += 1;
      if (p === end) return end;
    }
    line = end + 1;
  }
  return text.length;
}

const countRun = (text: string, i: number, ch: string): number => {
  let p = i;
  while (text[p] === ch) p += 1;
  return p - i;
};

/** `[label](dest)` の終端（`)` の直後）を返す。`[` / 改行を越えて探さないため全体で線形に収まる。 */
function markdownLinkEnd(text: string, i: number): number {
  let p = i + 1;
  while (p < text.length && text[p] !== "]" && text[p] !== "[" && text[p] !== "\n") p += 1;
  if (text[p] !== "]" || text[p + 1] !== "(") return -1;
  p += 2;
  while (p < text.length) {
    const ch = text[p];
    if (ch === ")") return p + 1;
    if (ch === " " || ch === "\n" || ch === "\t" || ch === "[" || ch === "]" || ch === "<" || ch === ">") return -1;
    p += 1;
  }
  return -1;
}

/** `<` 直後が `[A-Za-z/!]` のタグを `>` まで。改行・次の `<` で打ち切る。 */
function tagEnd(text: string, i: number): number {
  const next = text[i + 1];
  if (!next || !(/[A-Za-z/!]/.test(next))) return -1;
  for (let p = i + 1; p < text.length; p += 1) {
    const ch = text[p];
    if (ch === ">") return p + 1;
    if (ch === "<" || ch === "\n") return -1;
  }
  return -1;
}

function urlEnd(text: string, i: number): number {
  if (i > 0 && isAsciiWord(text[i - 1])) return -1;
  if (!URL_SCHEMES.some((scheme) => text.startsWith(scheme, i))) return -1;
  let p = i;
  let depth = 0;
  while (p < text.length && !/\s/.test(text[p]) && !URL_TERMINATORS.has(text[p])) {
    // 対応する `(` が URL 内に無い `)` は、URL を囲む括弧の閉じとみなす。
    if (text[p] === "(") depth += 1;
    else if (text[p] === ")") {
      if (depth === 0) break;
      depth -= 1;
    }
    p += 1;
  }
  return p;
}

/** 段落内のバッククォート連の開始位置を連長ごとに昇順で持つ索引。 */
function indexBacktickRuns(text: string, from: number, to: number): Map<number, number[]> {
  const runs = new Map<number, number[]>();
  let p = from;
  while (p < to) {
    if (text[p] !== "`") {
      p += 1;
      continue;
    }
    const n = countRun(text, p, "`");
    const starts = runs.get(n);
    if (starts) starts.push(p);
    else runs.set(n, [p]);
    p += n;
  }
  return runs;
}

/**
 * Stage A: フェンスドコードブロック（未閉じ含む）・インラインコード・Markdown リンク・生 URL・HTML/XML タグを
 * `protected`、それ以外を `prose` に分ける。単一パスで、隣接する同種スパンは結合して返す。
 */
export function splitProtectedSpans(text: string): ProtectedSpan[] {
  const spans: ProtectedSpan[] = [];
  const push = (kind: ProtectedSpan["kind"], start: number, end: number) => {
    if (end <= start) return;
    const last = spans[spans.length - 1];
    if (last && last.kind === kind) last.text += text.slice(start, end);
    else spans.push({ kind, text: text.slice(start, end), start });
  };
  // 走査位置は単調増加するため、段落（`\n\n` まで）ごとに 1 回だけ連長索引を作り、連長ごとの読み位置を進めて引く。
  let paragraphEnd = -1;
  let tickRuns = new Map<number, number[]>();
  const tickCursors = new Map<number, number>();
  let proseStart = 0;
  let i = 0;
  while (i < text.length) {
    let end = -1;
    const ch = text[i];
    if (isLineStart(text, i) && (ch === " " || ch === "`" || ch === "~")) {
      const fence = readFence(text, i);
      if (fence) end = fenceEnd(text, lineEnd(text, i), fence[0], fence[1]);
    }
    if (end < 0 && ch === "`") {
      const n = countRun(text, i, "`");
      if (paragraphEnd < i + n) {
        const found = text.indexOf("\n\n", i + n);
        paragraphEnd = found < 0 ? text.length : found;
        tickRuns = indexBacktickRuns(text, i, paragraphEnd);
        tickCursors.clear();
      }
      const starts = tickRuns.get(n);
      if (starts) {
        let cursor = tickCursors.get(n) ?? 0;
        while (cursor < starts.length && starts[cursor] < i + n) cursor += 1;
        tickCursors.set(n, cursor);
        if (cursor < starts.length) end = starts[cursor] + n;
      }
      if (end < 0) {
        i += n;
        continue;
      }
    }
    if (end < 0 && ch === "[") end = markdownLinkEnd(text, i);
    if (end < 0 && ch === "<") end = tagEnd(text, i);
    if (end < 0 && (ch === "h" || ch === "w" || ch === "f" || ch === "s")) end = urlEnd(text, i);
    if (end < 0) {
      i += 1;
      continue;
    }
    push("prose", proseStart, i);
    push("protected", i, end);
    proseStart = end;
    i = end;
  }
  push("prose", proseStart, text.length);
  return spans;
}

/** 辞書語の表記ごとの最長一致用索引。表記そのものと大文字化した索引キー表記の両方で一致する。 */
export interface GlossaryTermMatcher {
  byFirstChar: Map<string, string[]>;
}

export function createGlossaryTermMatcher(surfaces: Iterable<string>): GlossaryTermMatcher {
  const byFirstChar = new Map<string, string[]>();
  const seen = new Set<string>();
  for (const surface of surfaces) {
    const trimmed = surface.trim();
    const forms = [trimmed, normalizeTermKey(trimmed)];
    // 5 文字以上の大小混在語（例: Markdown, Mermaid, TypeScript）は小文字表記も索引化し、
    // 2〜4 文字の短い一般英単語への誤爆を避けつつ会話中の小文字言及を拾う。
    if (trimmed.length >= 5 && /[A-Z]/.test(trimmed) && /[a-z]/.test(trimmed)) {
      forms.push(trimmed.toLowerCase());
    }
    for (const form of forms) {
      if (form.length < 2 || seen.has(form)) continue;
      seen.add(form);
      const bucket = byFirstChar.get(form[0]);
      if (bucket) bucket.push(form);
      else byFirstChar.set(form[0], [form]);
    }
  }
  for (const bucket of byFirstChar.values()) bucket.sort((a, b) => b.length - a.length);
  return { byFirstChar };
}

const isPathChar = (ch: string): boolean => isAsciiWord(ch) || ch === "/" || ch === "\\" || ch === "." || ch === "-";

interface PathChainInfo {
  ok: boolean;
  hasStopWord: boolean;
}

/**
 * 区切り位置を含む `/`・`\` 連結の鎖が、末尾の `.`・`-` を除いてすべて大文字略語のセグメントから成るかを返す
 * 判定関数を作る（`C0/C1` は真、`api/C0/C1`・`MCP/ACP/index.ts` は偽）。
 * あわせて `ON/OFF` や `IN/OUT` のようにストップワードを含むトグル対かどうかも判定する。
 * 走査位置は単調増加するため直近の鎖だけ覚える。
 */
function createPathChainCheck(text: string): (separator: number) => PathChainInfo {
  let chainStart = -1;
  let chainEnd = -1;
  let info: PathChainInfo = { ok: false, hasStopWord: false };
  return (separator) => {
    if (separator >= chainStart && separator < chainEnd) return info;
    chainStart = separator;
    while (chainStart > 0 && isPathChar(text[chainStart - 1])) chainStart -= 1;
    chainEnd = separator + 1;
    while (chainEnd < text.length && isPathChar(text[chainEnd])) chainEnd += 1;
    let end = chainEnd;
    while (end > chainStart && (text[end - 1] === "." || text[end - 1] === "-")) end -= 1;
    const segments = text.slice(chainStart, end).split(/[/\\]/);
    const ok = segments.every((segment) => UPPER_ACRONYM_TOKEN.test(segment));
    const hasStopWord = ok && segments.some((segment) => CANDIDATE_STOP_WORDS.has(segment));
    info = { ok, hasStopWord };
    return info;
  };
}

function leftBoundaryOk(text: string, start: number, pathChainInfo: (separator: number) => PathChainInfo): boolean {
  if (start === 0) return true;
  const prev = text[start - 1];
  if (isAsciiWord(prev) || prev === "." || prev === "-" || prev === "$" || prev === "@" || prev === "#") return false;
  if (prev === "/" || prev === "\\") return pathChainInfo(start - 1).ok;
  return true;
}

function rightBoundaryOk(text: string, end: number, pathChainInfo: (separator: number) => PathChainInfo): boolean {
  if (end >= text.length) return true;
  const next = text[end];
  const after = text[end + 1] ?? "";
  if (isAsciiWord(next)) return false;
  if ((next === "." || next === "-") && after !== "" && isAsciiWord(after)) return false;
  if (next === ":" && after === "/") return false;
  if (next === "/" || next === "\\") return pathChainInfo(end).ok;
  return true;
}

const isUpperAlpha = (ch: string): boolean => ch >= "A" && ch <= "Z";

/** 4 文字以上の純英大文字語を 3 語以上含む、空白区切りの大文字語の並び（英文見出し）の範囲を返す。 */
function allCapsHeadingRanges(text: string, from: number, to: number): Array<[number, number]> {
  const ranges: Array<[number, number]> = [];
  let groupStart = -1;
  let groupEnd = -1;
  let longWords = 0;
  const flush = () => {
    if (longWords >= 3) ranges.push([groupStart, groupEnd]);
    groupStart = -1;
    longWords = 0;
  };
  let i = from;
  while (i < to) {
    if (!isAsciiWord(text[i])) {
      if (groupStart >= 0 && !(text[i] === " " && i === groupEnd)) flush();
      i += 1;
      continue;
    }
    let j = i;
    while (j < to && isAsciiWord(text[j])) j += 1;
    let upper = true;
    for (let k = i; k < j; k += 1) if (!isUpperAlpha(text[k])) upper = false;
    if (!upper) flush();
    else {
      if (groupStart < 0) groupStart = i;
      groupEnd = j;
      if (j - i >= 4) longWords += 1;
    }
    i = j;
  }
  flush();
  return ranges;
}

export interface AnnotateOptions {
  matcher: GlossaryTermMatcher;
  highlightUnknownAcronyms: boolean;
}

/**
 * Stage B: 保護スパン以外から辞書登録語（最長一致）と、`highlightUnknownAcronyms` 時は未登録の大文字略語候補を
 * ASCII Run 境界規則で検出し、表示用セグメント列へ分割する。1 パートの注釈は `MAX_ANNOTATIONS_PER_PART` 件まで。
 */
export function annotateMessageText(
  text: string,
  { matcher, highlightUnknownAcronyms }: AnnotateOptions,
  remaining = MAX_ANNOTATIONS_PER_PART,
): GlossarySegment[] {
  const limit = Math.min(remaining, MAX_ANNOTATIONS_PER_PART);
  const segments: GlossarySegment[] = [];
  let plainStart = 0;
  let count = 0;
  const emit = (start: number, end: number, registered: boolean) => {
    if (start > plainStart) segments.push({ kind: "text", text: text.slice(plainStart, start) });
    const surface = text.slice(start, end);
    segments.push({ kind: "term", text: surface, termKey: normalizeTermKey(surface), start, end, registered });
    plainStart = end;
    count += 1;
  };

  const pathChainInfo = createPathChainCheck(text);
  for (const span of splitProtectedSpans(text)) {
    if (count >= limit) break;
    if (span.kind === "protected") continue;
    const spanEnd = span.start + span.text.length;
    const headings = highlightUnknownAcronyms ? allCapsHeadingRanges(text, span.start, spanEnd) : [];
    let heading = 0;
    let i = span.start;
    while (i < spanEnd && count < limit) {
      const word = isAsciiWord(text[i]);
      if (!leftBoundaryOk(text, i, pathChainInfo)) {
        i += 1;
        continue;
      }
      const matched = matcher.byFirstChar
        .get(text[i])
        ?.find((form) => i + form.length <= spanEnd && text.startsWith(form, i) && rightBoundaryOk(text, i + form.length, pathChainInfo));
      if (matched) {
        emit(i, i + matched.length, true);
        i += matched.length;
        continue;
      }
      if (!word) {
        i += 1;
        continue;
      }
      let j = i;
      while (j < spanEnd && isAsciiWord(text[j])) j += 1;
      if (highlightUnknownAcronyms) {
        while (heading < headings.length && headings[heading][1] <= i) heading += 1;
        const inHeading = heading < headings.length && headings[heading][0] <= i;
        const candidate = text.slice(i, j);
        const inStopWordSlashChain =
          (i > 0 && (text[i - 1] === "/" || text[i - 1] === "\\") && pathChainInfo(i - 1).hasStopWord) ||
          (j < text.length && (text[j] === "/" || text[j] === "\\") && pathChainInfo(j).hasStopWord);
        if (
          !inHeading &&
          !inStopWordSlashChain &&
          UNREGISTERED_CANDIDATE.test(candidate) &&
          !CANDIDATE_STOP_WORDS.has(candidate) &&
          rightBoundaryOk(text, j, pathChainInfo)
        ) {
          emit(i, j, false);
        }
      }
      i = j;
    }
  }
  if (plainStart < text.length) segments.push({ kind: "text", text: text.slice(plainStart) });
  return segments;
}
