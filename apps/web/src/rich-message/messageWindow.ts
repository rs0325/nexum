export const INITIAL = { chars: 12_000, lines: 200 };
export const COMPACT = { chars: 2_000, lines: 40 };
export const SAFE = { chars: 96_000, lines: 1_600 };
type Size = typeof INITIAL;

function boundary(text: string, end: number) {
  return (text.codePointAt(end - 1) ?? 0) > 0xffff ? end - 1 : end;
}

/** 改行は直前の行に含め、単独で上限を超える行だけ途中で切る。 */
export function measure(text: string, limit: Size = INITIAL): Size {
  const stop = Math.min(text.length, limit.chars);
  const window = text.slice(0, stop);
  let pos = 0;
  let lines = 0;
  while (pos < stop && lines < limit.lines) {
    const nl = window.indexOf("\n", pos);
    const next = nl < 0 ? text.length : nl + 1;
    if (next > stop && pos > 0) break;
    pos = next > stop ? boundary(text, stop) : next;
    lines++;
  }
  return { chars: pos, lines };
}

export function exceedsSafeSize(text: string) {
  return text.length > SAFE.chars || measure(text, SAFE).chars < text.length;
}

export function plainChunks(text: string) {
  const chunks: string[] = [];
  for (let start = 0; start < text.length;) {
    const { chars } = measure(text.slice(start), { chars: 16_000, lines: 200 });
    chunks.push(text.slice(start, start + chars));
    start += chars;
  }
  return chunks;
}

function tailStart(text: string, limit: Size) {
  let start = text.length;
  for (let i = 0; i < limit.lines && start > 0; i++) {
    const end = text[start - 1] === "\n" ? start - 1 : start;
    const prev = end === 0 ? 0 : text.lastIndexOf("\n", end - 1) + 1;
    if (text.length - prev > limit.chars) {
      if (start !== text.length) break;
      const cut = text.length - limit.chars;
      return boundary(text, cut) === cut ? cut : cut + 1;
    }
    start = prev;
  }
  return start;
}

/** 省略行を数えつつ、切断位置をまたぐフェンスだけを補う。 */
export function messageWindow(text: string, limit: Size, tail: boolean, markdown: boolean) {
  const cut = tail ? tailStart(text, limit) : measure(text, limit).chars;
  const chars = tail ? cut : text.length - cut;
  if (!chars) return { body: text, chars, lines: 0 };
  let body = tail ? text.slice(cut) : text.slice(0, cut);
  let lines = 0;
  let fence: { marker: string; start: number; end: number } | undefined;
  for (let pos = 0; pos < text.length;) {
    const nl = text.indexOf("\n", pos);
    const next = nl < 0 ? text.length : nl + 1;
    if (tail ? pos < cut : next > cut) lines++;
    if (markdown && pos < cut) {
      const match = /^ {0,3}(`{3,}|~{3,})(.*)$/s.exec(text.slice(pos, Math.min(next, cut)));
      if (match) {
        const [, marker, info] = match;
        if (fence) {
          if (marker.startsWith(fence.marker) && !info.trim()) fence = undefined;
        } else if (marker[0] !== "`" || !info.includes("`")) {
          fence = { marker, start: pos, end: next };
        }
      }
    }
    pos = next;
  }
  if (fence) {
    const { marker, start, end } = fence;
    if (tail) body = marker + "\n" + body;
    else {
      if (/^ {0,3}[`~]+\s*(mermaid|html|css|csv|tsv)(?:\s|$)/i.test(text.slice(start, end))) {
        body = body.slice(0, start) + marker + "\n" + body.slice(end);
      }
      body += (body.endsWith("\n") ? "" : "\n") + marker;
    }
  }
  return { body, chars, lines };
}
