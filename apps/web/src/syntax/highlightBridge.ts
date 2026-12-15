/** 単一シンタックスハイライトトークン（React `<span>` 描画専用、`innerHTML` 不使用）。 */
export interface SyntaxToken {
  text: string;
  tokenType: string | null;
}

/** 1 行分のフラット化済みトークン列。 */
export type SyntaxLineTokens = SyntaxToken[];

const LANGUAGE_ALIASES: Record<string, string> = {
  rs: "rust",
  rust: "rust",
  ts: "typescript",
  mts: "typescript",
  cts: "typescript",
  typescript: "typescript",
  tsx: "tsx",
  js: "javascript",
  mjs: "javascript",
  cjs: "javascript",
  javascript: "javascript",
  jsx: "jsx",
  json: "json",
  jsonc: "json",
  toml: "toml",
  yaml: "yaml",
  yml: "yaml",
  sh: "bash",
  bash: "bash",
  zsh: "bash",
  shell: "bash",
  ps1: "powershell",
  psm1: "powershell",
  psd1: "powershell",
  pwsh: "powershell",
  powershell: "powershell",
  sql: "sql",
  py: "python",
  pyi: "python",
  python: "python",
  go: "go",
  golang: "go",
  css: "css",
  scss: "css",
  html: "markup",
  htm: "markup",
  xml: "markup",
  svg: "markup",
  markup: "markup",
  md: "markdown",
  mdx: "markdown",
  markdown: "markdown",
  diff: "diff",
  patch: "diff",
  dockerfile: "docker",
  docker: "docker",
  c: "c",
  h: "c",
  cpp: "cpp",
  cc: "cpp",
  cxx: "cpp",
  hpp: "cpp",
  hh: "cpp",
  hxx: "cpp",
  "c++": "cpp",
  clike: "clike",
};

/**
 * 言語識別子（例: `"rs"`, `"typescript"`）またはファイル名/パス（例: `"src/main.rs"`, `"Dockerfile"`）から
 * Prism 用の正規化言語名を解決する。未知言語は `null` を返す。
 */
export function normalizeSyntaxLanguage(langOrFileName?: string | null): string | null {
  if (!langOrFileName) return null;
  const trimmed = langOrFileName.trim().toLowerCase();
  if (!trimmed) return null;

  const direct = LANGUAGE_ALIASES[trimmed];
  if (direct) return direct;

  const baseName = trimmed.replace(/\\/g, "/").split("/").pop() ?? trimmed;
  if (baseName === "dockerfile" || baseName.startsWith("dockerfile.")) {
    return "docker";
  }

  const dotIdx = baseName.lastIndexOf(".");
  if (dotIdx >= 0 && dotIdx < baseName.length - 1) {
    const ext = baseName.slice(dotIdx + 1);
    return LANGUAGE_ALIASES[ext] ?? null;
  }

  return null;
}

/**
 * シンタックスハイライトエンジンを遅延チャンク (`./prismEngine`) から読み込み、
 * 行単位のトークン列を非同期返却する。
 */
export async function tokenizeCodeLinesAsync(
  code: string,
  langOrFileName?: string | null,
): Promise<SyntaxLineTokens[]> {
  const normalized = normalizeSyntaxLanguage(langOrFileName);
  const engine = await import("./prismEngine");
  return engine.tokenizeCodeLines(code, normalized);
}
