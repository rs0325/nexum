export type DiffRowKind = "hunk" | "context" | "add" | "del" | "meta";

export interface DiffRow {
  kind: DiffRowKind;
  oldLine?: number;
  newLine?: number;
  text: string;
}

export interface DiffFile {
  path: string;
  rows: DiffRow[];
}

const HUNK_HEADER = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/;

const HEADER_NEW_PATH = / (?:"b\/((?:[^"\\]|\\.)*)"|b\/(.+))$/;
const QUOTED_TOKEN = /\\([0-7]{3})|\\(.)|([^\\]+)/g;
const ESCAPES: Record<string, number> = { a: 7, b: 8, t: 9, n: 10, v: 11, f: 12, r: 13 };
const encoder = new TextEncoder();
const decoder = new TextDecoder();

/** git が `core.quotePath` で C 形式にクォートしたパス本体（両端の `"` を除いたもの）を UTF-8 として復元する。 */
function unquotePath(body: string): string {
  const bytes: number[] = [];
  for (const [, octal, escaped, literal] of body.matchAll(QUOTED_TOKEN)) {
    if (octal) bytes.push(parseInt(octal, 8));
    else if (escaped) bytes.push(ESCAPES[escaped] ?? escaped.charCodeAt(0));
    else bytes.push(...encoder.encode(literal));
  }
  return decoder.decode(new Uint8Array(bytes));
}

/** `rename to` / `+++` 行のパス部分。クォートされていれば復元する。 */
function metaPath(value: string): string {
  return value.startsWith('"') && value.endsWith('"') ? unquotePath(value.slice(1, -1)) : value;
}

function filePath(header: string): string {
  const match = HEADER_NEW_PATH.exec(header);
  if (!match) return header.slice("diff --git ".length);
  return match[1] !== undefined ? unquotePath(match[1]) : match[2];
}

/** `git diff` の unified diff をファイル単位の行へ分解し、旧/新の行番号を割り当てる。 */
export function parseUnifiedDiff(text: string): DiffFile[] {
  const files: DiffFile[] = [];
  let current: DiffFile | null = null;
  let oldLine = 0;
  let newLine = 0;
  let inHunk = false;
  for (const line of text.split(/\r?\n/)) {
    if (line.startsWith("diff --git ")) {
      current = { path: filePath(line), rows: [] };
      files.push(current);
      inHunk = false;
      continue;
    }
    if (!current) continue;
    const hunk = HUNK_HEADER.exec(line);
    if (hunk) {
      oldLine = Number(hunk[1]);
      newLine = Number(hunk[2]);
      inHunk = true;
      current.rows.push({ kind: "hunk", text: line });
    } else if (!inHunk) {
      // 100% rename のようにハンクを持たない差分も、変更内容をメタ行として表示する。
      if (line.startsWith("rename to ")) current.path = metaPath(line.slice("rename to ".length));
      else if (line.startsWith("+++ b/")) current.path = line.slice("+++ b/".length);
      else if (line.startsWith('+++ "b/')) current.path = metaPath(line.slice("+++ ".length)).slice("b/".length);
      if (line.startsWith("Binary files") || line.startsWith("rename from ") || line.startsWith("rename to ")) {
        current.rows.push({ kind: "meta", text: line });
      }
    } else if (line.startsWith("+")) {
      current.rows.push({ kind: "add", newLine: newLine++, text: line.slice(1) });
    } else if (line.startsWith("-")) {
      current.rows.push({ kind: "del", oldLine: oldLine++, text: line.slice(1) });
    } else if (line.startsWith(" ")) {
      current.rows.push({ kind: "context", oldLine: oldLine++, newLine: newLine++, text: line.slice(1) });
    } else if (line.startsWith("\\")) {
      current.rows.push({ kind: "meta", text: line });
    }
  }
  return files;
}
