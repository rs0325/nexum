import "./file-kind.css";

/** ファイル名・パスの文字色を決める種別。値は `data-file-kind` 属性として `file-kind.css` と対応する。 */
export type FileKind =
  | "directory"
  | "code-rust"
  | "code-ts"
  | "code-js"
  | "code-py"
  | "code-style"
  | "code-markup"
  | "script"
  | "config"
  | "doc"
  | "image";

const FILE_PATTERNS: [FileKind, RegExp][] = [
  ["code-rust", /\.rs$/],
  ["code-ts", /\.(?:tsx?|mts|cts)$/],
  ["code-js", /\.(?:jsx?|mjs|cjs)$/],
  ["code-py", /\.pyi?$/],
  ["code-style", /\.(?:css|scss|less)$/],
  ["code-markup", /\.(?:html?|vue|svelte|xml)$/],
  ["script", /\.(?:sh|bash|zsh|ps1|bat|cmd)$|^(?:dockerfile|makefile)$/],
  ["config", /\.(?:jsonc?|toml|ya?ml|ini|lock|sql)$|^\.env/],
  ["doc", /\.(?:mdx?|txt|rst)$|^(?:license|notice)$/],
  ["image", /\.(?:png|jpe?g|gif|webp|svg|ico|bmp|avif)$/],
];

/**
 * パスまたはファイル名を文字色用の種別へ分類する。クエリと `#L10-L20` 形式の行アンカーは無視する。
 * 未知の拡張子は `undefined` を返し、呼び出し側の既存文字色を維持させる。
 */
export function classifyFileKind(pathOrName: string, { isDir }: { isDir?: boolean } = {}): FileKind | undefined {
  const path = pathOrName.replace(/\?.*$|#L\d[^\\/]*$/i, "");
  if (isDir || /[\\/]$/.test(path)) return "directory";
  const name = path.slice(Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\")) + 1).toLowerCase();
  return FILE_PATTERNS.find(([, pattern]) => pattern.test(name))?.[0];
}
