import { validateExternalUrl } from "../desktop-shell";
import { classifyLinkUrl } from "../rich-message/clipboardFormatters";

/** メッセージ内リンクから解析したファイル参照（行番号は 1 始まり）。 */
export interface FileLinkTarget {
  path: string;
  startLine?: number;
  endLine?: number;
  column?: number;
}

export type ParsedLinkTarget =
  | { kind: "url"; href: string }
  | { kind: "mailto"; href: string }
  | { kind: "file"; target: FileLinkTarget }
  | { kind: "blocked" };

const LINE_ANCHOR = /#L(\d+)(?:C(\d+))?(?:-L?(\d+)(?:C\d+)?)?$/i;
const LINE_SUFFIX = /:(\d+)(?::(\d+))?$/;
const TILDE_PATH = /^~(?:[\\/]|$)/;
const PATH_LIKE =
  /^(?:~[\\/]|[A-Za-z]:[\\/]|\.{1,2}[\\/]|[\\/](?![\\/]))?(?:[\w.@+-]+[\\/])+[\w.@+-]*\.[A-Za-z0-9]{1,10}$/;

function positive(value: string | undefined): number | undefined {
  if (value === undefined) return undefined;
  const parsed = Number(value);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : undefined;
}

/** `path:42:10` / `path#L42-L55` の行番号指定を分離する。ドライブレター `C:` は行番号として扱わない。 */
function splitLineSpec(raw: string): FileLinkTarget {
  const anchor = LINE_ANCHOR.exec(raw);
  if (anchor) {
    return {
      path: raw.slice(0, anchor.index),
      startLine: positive(anchor[1]),
      column: positive(anchor[2]),
      endLine: positive(anchor[3]),
    };
  }
  const suffix = LINE_SUFFIX.exec(raw);
  if (suffix && suffix.index > 1) {
    return { path: raw.slice(0, suffix.index), startLine: positive(suffix[1]), column: positive(suffix[2]) };
  }
  return { path: raw };
}

function withoutUndefined(target: FileLinkTarget): FileLinkTarget {
  const result: FileLinkTarget = { path: target.path };
  if (target.startLine !== undefined) result.startLine = target.startLine;
  if (target.endLine !== undefined && target.startLine !== undefined && target.endLine >= target.startLine) {
    result.endLine = target.endLine;
  }
  if (target.column !== undefined) result.column = target.column;
  return result;
}

/**
 * Markdown リンク先を URL / ファイル参照へ分類する。
 * `http:` / `https:` は URL、`file://`・相対パス・絶対パス（行番号付き含む）はファイル、危険スキームは遮断する。
 */
export function parseLinkTarget(rawHref: string): ParsedLinkTarget {
  const trimmed = rawHref.trim();
  // `[詳細](#details)` などのページ内アンカーはファイル参照ではない。
  if (!trimmed || trimmed.startsWith("#")) return { kind: "blocked" };
  if (/^https?:/i.test(trimmed)) {
    const href = validateExternalUrl(trimmed);
    return href ? { kind: "url", href } : { kind: "blocked" };
  }
  if (/^mailto:/i.test(trimmed)) {
    const classified = classifyLinkUrl(trimmed);
    return classified.kind === "mailto" ? { kind: "mailto", href: classified.href } : { kind: "blocked" };
  }
  // `javascript:1` などを「パス + 行番号」と誤認しないよう、file 以外のスキームはここで遮断する。
  if (/^[A-Za-z][A-Za-z0-9+.-]+:/.test(trimmed) && !/^file:\/\//i.test(trimmed)) return { kind: "blocked" };
  const spec = splitLineSpec(trimmed);
  const classified = classifyLinkUrl(spec.path);
  if (classified.kind !== "local_file") return { kind: "blocked" };
  return { kind: "file", target: withoutUndefined({ ...spec, path: classified.path }) };
}

/** インラインコード等の素のテキストがファイルパス（行番号付き可）に見える場合だけファイル参照を返す。 */
export function detectFilePathText(text: string): FileLinkTarget | null {
  const trimmed = text.trim();
  if (!trimmed || /\s/.test(trimmed)) return null;
  if (/^file:\/\//i.test(trimmed)) {
    const parsed = parseLinkTarget(trimmed);
    return parsed.kind === "file" ? parsed.target : null;
  }
  const spec = splitLineSpec(trimmed);
  if (!PATH_LIKE.test(spec.path)) return null;
  const parsed = parseLinkTarget(trimmed);
  return parsed.kind === "file" ? parsed.target : null;
}

/** `.html` / `.htm` ファイルか。 */
export function isHtmlPath(path: string): boolean {
  return /\.html?$/i.test(path);
}

/** パスの末尾要素（ファイル名）。 */
export function baseName(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

export function isAbsolutePath(path: string): boolean {
  return /^[A-Za-z]:[\\/]/.test(path) || path.startsWith("/") || path.startsWith("\\");
}

/** 区切り文字を `/` に統一し、Windows ドライブパスは大小文字を無視できるよう小文字化した比較キー。 */
export function comparable(path: string): string {
  const slashed = path.replace(/\\/g, "/").replace(/\/+$/, "");
  return /^[A-Za-z]:/.test(slashed) ? slashed.toLowerCase() : slashed;
}

/** 区切り文字と Windows ドライブの大小文字を無視して同一パスか判定する。 */
export function samePath(a: string, b: string): boolean {
  return comparable(a) === comparable(b);
}

/** `.` / `..` を畳み込みながらルート配下へ結合する。 */
function joinNormalized(root: string, relative: string): string {
  const separator = root.includes("\\") ? "\\" : "/";
  const segments = root.replace(/[\\/]+$/, "").split(/[\\/]/);
  for (const part of relative.split(/[\\/]/)) {
    if (!part || part === ".") continue;
    if (part === "..") {
      if (segments.length > 1) segments.pop();
      continue;
    }
    segments.push(part);
  }
  const joined = segments.join(separator);
  // ドライブ単独 `C:` はカレントディレクトリ相対になるため、ルート `C:\` / `C:/` へ補う。
  return joined === "" || /^[A-Za-z]:$/.test(joined) ? `${joined}${separator}` : joined;
}

/** ワークスペースルート基準でフルパスへ解決する。絶対パス・`~` 始まり・ルート不明の相対パスはそのまま返す。 */
export function resolveWorkspacePath(path: string, root?: string): string {
  if (isAbsolutePath(path) || TILDE_PATH.test(path) || !root) return path;
  return joinNormalized(root, path);
}

/** ワークスペースルート基準の `/` 区切り相対パスへ変換する。ルート外の絶対パスや `~` 始まりは `/` 正規化したまま返す。 */
export function toRelativePath(path: string, root?: string): string {
  const slashed = path.replace(/\\/g, "/");
  if (TILDE_PATH.test(path)) return slashed;
  if (!isAbsolutePath(path)) return slashed.replace(/^(?:\.\/)+/, "");
  if (!root) return slashed;
  const base = comparable(root);
  const target = comparable(path);
  if (target === base) return ".";
  if (target.startsWith(`${base}/`)) return slashed.slice(base.length + 1);
  return slashed;
}

/** ルートから対象パスまでの祖先ディレクトリ（ルート自身を含み、対象自身は含まない）。 */
export function ancestorDirs(path: string, root: string): string[] {
  const relative = toRelativePath(resolveWorkspacePath(path, root), root);
  if (relative === "." || isAbsolutePath(relative)) return [root];
  const parts = relative.split("/").filter(Boolean);
  const dirs = [root];
  for (let i = 0; i < parts.length - 1; i += 1) {
    dirs.push(joinNormalized(root, parts.slice(0, i + 1).join("/")));
  }
  return dirs;
}
