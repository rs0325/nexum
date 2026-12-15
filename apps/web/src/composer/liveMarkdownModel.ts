/** ライブ編集で扱う行ブロック種別。 */
export type LiveBlockKind =
  | "paragraph"
  | "heading"
  | "blockquote"
  | "bullet_item"
  | "ordered_item"
  | "task_item"
  | "code_fence";

/**
 * Markdown 原文の 1 行（`code_fence` は開始〜終了フェンスの複数行）を表す編集ブロック。
 * `prefix + content + suffix` が原文の部分文字列そのもので、ブロック同士は `\n` で連結される。
 */
export interface LiveBlock {
  /** 描画キー。内容・種別が変わっても同じ行である限り維持する。 */
  id: string;
  kind: LiveBlockKind;
  /** 画面に出さない構文記号の原文（`"# "`、`"  - [x] "`、`` "```ts\n" `` など）。 */
  prefix: string;
  /** textarea で編集する本文。 */
  content: string;
  /** `code_fence` の閉じフェンス（直前の改行を含む）。他の種別では空文字。 */
  suffix: string;
  level?: 1 | 2 | 3;
  indent?: string;
  /** 箇条書き・タスクは `-` / `*` / `+`、番号付きリストは区切り文字 `.` / `)`。 */
  marker?: string;
  ordinal?: number;
  checked?: boolean;
  lang?: string;
}

/** 全文中での位置。`offset` は本文（`content`）内のローカル位置。 */
export interface LiveBlockPosition {
  index: number;
  id: string;
  offset: number;
}

const HEADING_RE = /^(#{1,3}) /;
const TASK_RE = /^([ \t]*)([-*+]) \[([ xX])\] /;
const BULLET_RE = /^([ \t]*)([-*+]) /;
const ORDERED_RE = /^([ \t]*)(\d{1,9})([.)]) /;
const QUOTE_RE = /^> /;
const FENCE_OPEN_RE = /^ {0,3}(`{3,}|~{3,})([^`]*)$/;
/** 段落でフェンスを打ち、続けて Space を打った状態（言語名は任意）。 */
const FENCE_TRIGGER_SPACE_RE = /^(`{3,}|~{3,})([^\s`]*) $/;
/** 段落でフェンスを打ち、行末で Enter を押せる状態。 */
const FENCE_TRIGGER_RE = /^(`{3,}|~{3,})([^\s`]*)$/;

let idSeq = 0;

export function createLiveBlockId(): string {
  idSeq += 1;
  return `lb${idSeq}`;
}

type LineBlock = Omit<LiveBlock, "id" | "suffix">;

/** フェンス以外の 1 行を種別判定し、構文記号と本文へ分ける。 */
export function classifyLine(line: string): LineBlock {
  let m = HEADING_RE.exec(line);
  if (m) return { kind: "heading", prefix: m[0], content: line.slice(m[0].length), level: m[1].length as 1 | 2 | 3 };
  m = TASK_RE.exec(line);
  if (m) {
    return {
      kind: "task_item",
      prefix: m[0],
      content: line.slice(m[0].length),
      indent: m[1],
      marker: m[2],
      checked: m[3] !== " ",
    };
  }
  m = BULLET_RE.exec(line);
  if (m) return { kind: "bullet_item", prefix: m[0], content: line.slice(m[0].length), indent: m[1], marker: m[2] };
  m = ORDERED_RE.exec(line);
  if (m) {
    return {
      kind: "ordered_item",
      prefix: m[0],
      content: line.slice(m[0].length),
      indent: m[1],
      ordinal: Number(m[2]),
      marker: m[3],
    };
  }
  if (QUOTE_RE.test(line)) return { kind: "blockquote", prefix: "> ", content: line.slice(2) };
  return { kind: "paragraph", prefix: "", content: line };
}

/** Markdown 原文を行ブロック列へ分解する。`serializeLiveBlocks(parseLiveBlocks(raw)) === raw` が常に成り立つ。 */
export function parseLiveBlocks(raw: string): LiveBlock[] {
  const lines = raw.split("\n");
  const blocks: LiveBlock[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const open = FENCE_OPEN_RE.exec(lines[i]);
    if (!open) {
      blocks.push({ id: createLiveBlockId(), suffix: "", ...classifyLine(lines[i]) });
      continue;
    }
    const close = new RegExp(`^ {0,3}${open[1][0]}{${open[1].length},}\\s*$`);
    let end = i + 1;
    while (end < lines.length && !close.test(lines[end])) end += 1;
    const body = lines.slice(i + 1, end);
    const closed = end < lines.length;
    blocks.push({
      id: createLiveBlockId(),
      kind: "code_fence",
      prefix: lines[i] + (i + 1 < lines.length ? "\n" : ""),
      content: body.join("\n"),
      suffix: closed ? (body.length > 0 ? "\n" : "") + lines[end] : "",
      marker: open[1],
      lang: open[2].trim(),
    });
    i = closed ? end : lines.length;
  }
  return blocks;
}

export function blockText(block: LiveBlock): string {
  return block.prefix + block.content + block.suffix;
}

export function serializeLiveBlocks(blocks: readonly LiveBlock[]): string {
  return blocks.map(blockText).join("\n");
}

/** 各ブロックの全文中の開始位置。 */
export function blockStarts(blocks: readonly LiveBlock[]): number[] {
  const starts: number[] = [];
  let offset = 0;
  for (const block of blocks) {
    starts.push(offset);
    offset += blockText(block).length + 1;
  }
  return starts;
}

/** ブロック本文内のローカル位置を全文基準の位置へ変換する。 */
export function localOffsetToGlobal(blocks: readonly LiveBlock[], blockId: string, localOffset: number): number {
  const index = blocks.findIndex((b) => b.id === blockId);
  if (index < 0) return 0;
  return blockStarts(blocks)[index] + blocks[index].prefix.length + localOffset;
}

/** 全文基準の位置を、それを含むブロックの本文内ローカル位置へ変換する（構文記号内は本文端へ丸める）。 */
export function globalOffsetToLocal(blocks: readonly LiveBlock[], globalOffset: number): LiveBlockPosition {
  const starts = blockStarts(blocks);
  let index = blocks.length - 1;
  for (let i = 0; i < blocks.length; i += 1) {
    if (globalOffset <= starts[i] + blockText(blocks[i]).length) {
      index = i;
      break;
    }
  }
  const block = blocks[index];
  const offset = Math.max(0, Math.min(block.content.length, globalOffset - starts[index] - block.prefix.length));
  return { index, id: block.id, offset };
}

/**
 * 外部から全文が差し替わったときに、前後の一致するブロックへ旧 ID を引き継ぐ。
 * 編集中の行の textarea を再マウントせず、フォーカスと IME を維持するため。
 */
export function reconcileLiveBlockIds(prev: readonly LiveBlock[], next: LiveBlock[]): LiveBlock[] {
  let head = 0;
  while (head < prev.length && head < next.length && blockText(prev[head]) === blockText(next[head])) head += 1;
  let tail = 0;
  while (
    tail < prev.length - head &&
    tail < next.length - head &&
    blockText(prev[prev.length - 1 - tail]) === blockText(next[next.length - 1 - tail])
  ) {
    tail += 1;
  }
  // 変更区間は位置対応で ID を引き継ぐ（1 行の書き換えは同じ textarea のまま反映する）。
  return next.map((block, i) => {
    let source: LiveBlock | undefined;
    if (i < head) source = prev[i];
    else if (i >= next.length - tail) source = prev[prev.length - (next.length - i)];
    else if (i < prev.length - tail) source = prev[i];
    return source ? { ...block, id: source.id } : block;
  });
}

/** 本文を差し替える。本文のないフェンスへ書き込む場合は区切りの改行を補う。 */
export function withContent(block: LiveBlock, content: string): LiveBlock {
  if (block.kind !== "code_fence" || content === "") return { ...block, content };
  return {
    ...block,
    content,
    prefix: block.prefix.endsWith("\n") ? block.prefix : `${block.prefix}\n`,
    suffix: block.suffix && !block.suffix.startsWith("\n") ? `\n${block.suffix}` : block.suffix,
  };
}

/** 構文記号を外して段落へ戻す。 */
export function toParagraph(block: LiveBlock): LiveBlock {
  return { id: block.id, kind: "paragraph", prefix: "", content: block.content, suffix: "" };
}

function listPrefix(block: LiveBlock): string {
  const indent = block.indent ?? "";
  if (block.kind === "ordered_item") return `${indent}${block.ordinal}${block.marker} `;
  if (block.kind === "task_item") return `${indent}${block.marker} [${block.checked ? "x" : " "}] `;
  return `${indent}${block.marker} `;
}

/** タスクのチェック状態を切り替える。 */
export function setTaskChecked(block: LiveBlock, checked: boolean): LiveBlock {
  const next = { ...block, checked };
  return { ...next, prefix: listPrefix(next) };
}

function withOrdinal(block: LiveBlock, ordinal: number): LiveBlock {
  const next = { ...block, ordinal };
  return { ...next, prefix: listPrefix(next) };
}

/** 改行で継続する次ブロック（本文は `content`）。継続対象外の種別は `null`。 */
export function continuationBlock(block: LiveBlock, content: string): LiveBlock | null {
  const base = { id: createLiveBlockId(), content, suffix: "" };
  switch (block.kind) {
    case "blockquote":
      return { ...base, kind: "blockquote", prefix: "> " };
    case "bullet_item":
      return { ...base, kind: "bullet_item", prefix: listPrefix(block), indent: block.indent, marker: block.marker };
    case "task_item": {
      const next: LiveBlock = { ...base, kind: "task_item", prefix: "", indent: block.indent, marker: block.marker, checked: false };
      return { ...next, prefix: listPrefix(next) };
    }
    case "ordered_item": {
      const next: LiveBlock = { ...base, kind: "ordered_item", prefix: "", indent: block.indent, marker: block.marker };
      return withOrdinal(next, (block.ordinal ?? 0) + 1);
    }
    default:
      return null;
  }
}

/** `from` 以降の同じインデントの連続した番号付き項目を、直前の番号から連番に揃える。 */
export function renumberOrderedFrom(blocks: LiveBlock[], from: number): LiveBlock[] {
  const next = [...blocks];
  for (let i = from; i < next.length && i > 0; i += 1) {
    const prev = next[i - 1];
    const cur = next[i];
    if (cur.kind !== "ordered_item" || prev.kind !== "ordered_item" || cur.indent !== prev.indent) break;
    const ordinal = (prev.ordinal ?? 0) + 1;
    if (cur.ordinal === ordinal) break;
    next[i] = withOrdinal(cur, ordinal);
  }
  return next;
}

/** 段落のフェンス入力（`` ``` `` + 任意の言語名）をコードブロックへ変換する。対象外なら `null`。 */
export function codeFenceFromParagraph(block: LiveBlock, trigger: "space" | "enter"): LiveBlock | null {
  if (block.kind !== "paragraph") return null;
  const m = (trigger === "space" ? FENCE_TRIGGER_SPACE_RE : FENCE_TRIGGER_RE).exec(block.content);
  if (!m) return null;
  return {
    id: block.id,
    kind: "code_fence",
    prefix: `${m[1]}${m[2]}\n`,
    content: "",
    suffix: `\n${m[1]}`,
    marker: m[1],
    lang: m[2],
  };
}

/**
 * 1 行ブロックの本文変更に入力ルールを適用する。直前の本文では成立していなかった構文記号
 * （`# ` / `> ` / `- ` / `1. ` / `- [ ] ` / `` ``` `` + Space）が成立した瞬間だけ変換し、
 * 変換不要なら `null` を返す（Undo で戻した記号を打鍵のたびに再変換しないため）。
 */
export function applyInputRule(block: LiveBlock, previousContent: string): LiveBlock | null {
  if (block.kind === "code_fence") return null;
  const fence = codeFenceFromParagraph(block, "space");
  if (fence && !FENCE_TRIGGER_SPACE_RE.test(previousContent)) return fence;
  const next = classifyLine(block.prefix + block.content);
  if (next.prefix === block.prefix) return null;
  if (classifyLine(block.prefix + previousContent).prefix !== block.prefix) return null;
  return { id: block.id, suffix: "", ...next };
}
