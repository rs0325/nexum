import { marked, type Token, type Tokens } from "marked";
import { exceedsSafeSize } from "./messageWindow";

/** クリップボードへテキストを書き込む。失敗時は例外を投げず false を返す。 */
export async function copyToClipboard(text: string): Promise<boolean> {
  if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // 権限不足や非セキュアコンテキスト時はフォールバックへ進む。
    }
  }
  if (typeof document !== "undefined") {
    const textarea = document.createElement("textarea");
    try {
      textarea.value = text;
      textarea.setAttribute("readonly", "true");
      textarea.style.position = "fixed";
      textarea.style.opacity = "0";
      textarea.style.pointerEvents = "none";
      document.body.appendChild(textarea);
      textarea.select();
      return document.execCommand?.("copy") ?? false;
    } catch {
      return false;
    } finally {
      textarea.remove();
    }
  }
  return false;
}

/** RFC 4180 に従って CSV セルをエスケープする。 */
export function escapeCsvCell(value: string): string {
  if (/[",\r\n]/.test(value)) {
    return `"${value.replace(/"/g, '""')}"`;
  }
  return value;
}

/** ヘッダ配列と行配列を RFC 4180 CSV 文字列へ変換する。 */
export function tableToCsv(headers: string[], rows: string[][]): string {
  const allRows = headers.length > 0 ? [headers, ...rows] : rows;
  return allRows.map((row) => row.map((cell) => escapeCsvCell(cell)).join(",")).join("\n");
}

function escapeMarkdownCell(value: string): string {
  return value.replace(/\r\n|\r|\n/g, "<br>").replace(/\|/g, "\\|").trim();
}

/** ヘッダ配列と行配列を GFM Markdown テーブル文字列へ変換する。 */
export function tableToMarkdown(headers: string[], rows: string[][]): string {
  let columnCount = headers.length;
  for (let i = 0; i < rows.length; i += 1) {
    if (rows[i].length > columnCount) {
      columnCount = rows[i].length;
    }
  }
  if (columnCount === 0) return "";

  const normalizedHeaders = Array.from({ length: columnCount }, (_, idx) =>
    escapeMarkdownCell(headers[idx] ?? ""),
  );
  const separator = Array.from({ length: columnCount }, () => "---");
  const normalizedRows = rows.map((row) =>
    Array.from({ length: columnCount }, (_, idx) => escapeMarkdownCell(row[idx] ?? "")),
  );

  const lines = [
    `| ${normalizedHeaders.join(" | ")} |`,
    `| ${separator.join(" | ")} |`,
    ...normalizedRows.map((row) => `| ${row.join(" | ")} |`),
  ];
  return lines.join("\n");
}

/**
 * RFC 4180 準拠の CSV / TSV パーサ。
 * クォート内の区切り文字・改行・二重引用符エスケープ (`""`) を正しく復元する。
 */
export function parseDelimitedText(input: string, delimiter: "," | "\t"): string[][] {
  const rows: string[][] = [];
  let currentRow: string[] = [];
  let currentField = "";
  let inQuotes = false;
  let i = 0;

  // 先頭 BOM を除去する。
  const text = input.startsWith("\uFEFF") ? input.slice(1) : input;

  while (i < text.length) {
    const ch = text[i];

    if (inQuotes) {
      if (ch === '"') {
        if (text[i + 1] === '"') {
          currentField += '"';
          i += 2;
          continue;
        }
        inQuotes = false;
        i += 1;
        continue;
      }
      currentField += ch;
      i += 1;
      continue;
    }

    if (ch === '"' && currentField.length === 0) {
      inQuotes = true;
      i += 1;
      continue;
    }

    if (ch === delimiter) {
      currentRow.push(currentField);
      currentField = "";
      i += 1;
      continue;
    }

    if (ch === "\r" || ch === "\n") {
      currentRow.push(currentField);
      currentField = "";
      rows.push(currentRow);
      currentRow = [];
      if (ch === "\r" && text[i + 1] === "\n") {
        i += 2;
      } else {
        i += 1;
      }
      continue;
    }

    currentField += ch;
    i += 1;
  }

  if (currentField.length > 0 || currentRow.length > 0) {
    currentRow.push(currentField);
    rows.push(currentRow);
  }

  // 末尾の完全空行のみ取り除く。
  while (rows.length > 0) {
    const last = rows[rows.length - 1];
    if (last.length === 1 && last[0] === "") {
      rows.pop();
    } else {
      break;
    }
  }

  return rows;
}

function inlineTokensToText(tokens: Token[] | undefined): string {
  if (!tokens || tokens.length === 0) return "";
  return tokens
    .map((token) => {
      switch (token.type) {
        case "text": {
          const textToken = token as Tokens.Text;
          return textToken.tokens ? inlineTokensToText(textToken.tokens) : textToken.text;
        }
        case "escape":
          return (token as Tokens.Escape).text;
        case "codespan":
          return (token as Tokens.Codespan).text;
        case "br":
          return "\n";
        case "strong":
          return inlineTokensToText((token as Tokens.Strong).tokens);
        case "em":
          return inlineTokensToText((token as Tokens.Em).tokens);
        case "del":
          return inlineTokensToText((token as Tokens.Del).tokens);
        case "link":
          return inlineTokensToText((token as Tokens.Link).tokens) || (token as Tokens.Link).text;
        case "image":
          return (token as Tokens.Image).text;
        case "html":
          return (token as Tokens.HTML).text;
        default:
          return "text" in token && typeof token.text === "string" ? token.text : "";
      }
    })
    .join("");
}

function blockTokensToPlainText(tokens: Token[]): string {
  const parts: string[] = [];

  for (const token of tokens) {
    switch (token.type) {
      case "space":
        break;
      case "heading": {
        const heading = token as Tokens.Heading;
        parts.push(inlineTokensToText(heading.tokens));
        break;
      }
      case "paragraph": {
        const paragraph = token as Tokens.Paragraph;
        parts.push(inlineTokensToText(paragraph.tokens));
        break;
      }
      case "text": {
        const textToken = token as Tokens.Text;
        parts.push(textToken.tokens ? inlineTokensToText(textToken.tokens) : textToken.text);
        break;
      }
      case "code": {
        const code = token as Tokens.Code;
        parts.push(code.text);
        break;
      }
      case "blockquote": {
        const quote = token as Tokens.Blockquote;
        parts.push(blockTokensToPlainText(quote.tokens));
        break;
      }
      case "list": {
        const list = token as Tokens.List;
        const lines = list.items.map((item, index) => {
          const prefix = item.task
            ? item.checked
              ? "[x] "
              : "[ ] "
            : list.ordered
              ? `${(typeof list.start === "number" ? list.start : 1) + index}. `
              : "- ";
          const body = blockTokensToPlainText(item.tokens).replace(/\n+/g, "\n  ");
          return `${prefix}${body}`;
        });
        parts.push(lines.join("\n"));
        break;
      }
      case "table": {
        const table = token as Tokens.Table;
        const headerLine = table.header.map((cell) => inlineTokensToText(cell.tokens)).join("\t");
        const rowLines = table.rows.map((row) =>
          row.map((cell) => inlineTokensToText(cell.tokens)).join("\t"),
        );
        parts.push([headerLine, ...rowLines].join("\n"));
        break;
      }
      case "hr":
        parts.push("---");
        break;
      case "html":
        parts.push((token as Tokens.HTML).text.trim());
        break;
      default:
        if ("raw" in token && typeof token.raw === "string" && token.raw.trim()) {
          parts.push(token.raw.trim());
        }
        break;
    }
  }

  return parts.filter((part) => part.length > 0).join("\n\n");
}

/** Markdown 文字列を整形済みのプレーンテキストへ変換する。 */
export function markdownToPlainText(markdown: string): string {
  if (exceedsSafeSize(markdown)) {
    // 巨大本文では行頭の装飾とフェンスだけを除き、コードの内容は保持する。
    let marker = "";
    return markdown.replace(/^ {0,3}(?:([`~]{3,})([^\n]*)|(?:#{1,6}|>|[-+*])[ \t]+)/gm,
      (prefix, fence: string | undefined, info: string) => {
        if (!marker) {
          if (fence) marker = fence;
          return "";
        }
        if (!fence?.startsWith(marker) || info.trim()) return prefix;
        marker = "";
        return "";
      });
  }
  const tokens = marked.lexer(markdown, { gfm: true, breaks: false });
  return blockTokensToPlainText(tokens);
}

/** テーブルトークンのセル文字列を抽出する。 */
export function extractTableData(table: Tokens.Table): { headers: string[]; rows: string[][] } {
  const headers = table.header.map((cell) => inlineTokensToText(cell.tokens).trim());
  const rows = table.rows.map((row) => row.map((cell) => inlineTokensToText(cell.tokens).trim()));
  return { headers, rows };
}

export type SafeLinkClassification =
  | { kind: "external"; href: string }
  | { kind: "mailto"; href: string }
  | { kind: "local_file"; path: string }
  | { kind: "blocked" };

function decodeFileUrlPath(raw: string): string | null {
  try {
    const parsed = new URL(raw);
    if (parsed.protocol !== "file:") return null;
    // リモートホスト指定（UNC/SMB 漏洩経路）は拒否する。
    if (parsed.hostname && parsed.hostname.toLowerCase() !== "localhost") {
      return null;
    }
    let decoded = decodeURIComponent(parsed.pathname);
    // Windows ドライブレター表記 `/C:/foo` を `C:/foo` へ正規化する。
    if (/^\/[A-Za-z]:\//.test(decoded)) {
      decoded = decoded.slice(1);
    }
    return decoded || null;
  } catch {
    return null;
  }
}

/**
 * リンク URL の安全性を分類する。
 * `https:` / `http:` / `mailto:` のみナビゲーションを許可し、`javascript:` / `data:` 等を遮断する。
 */
export function classifyLinkUrl(rawHref: string): SafeLinkClassification {
  const trimmed = rawHref.trim().replace(/^\\\\\?\\(?=[a-z]:[\\/])/i, "");
  if (!trimmed) return { kind: "blocked" };
  // 制御文字が含まれる URL は拒否する。
  if (/[\u0000-\u001F\u007F]/.test(trimmed)) return { kind: "blocked" };
  // UNC / プロトコル相対パスは拒否する。
  if (trimmed.startsWith("\\\\") || trimmed.startsWith("//")) return { kind: "blocked" };

  const lower = trimmed.toLowerCase();
  if (lower.startsWith("file://")) {
    const localPath = decodeFileUrlPath(trimmed);
    return localPath ? { kind: "local_file", path: localPath } : { kind: "blocked" };
  }

  // 相対パスやローカル絶対パス（Windows ドライブパス含む）は安全チップ扱い。
  if (/^[A-Za-z]:[\\/]/.test(trimmed)) {
    return { kind: "local_file", path: trimmed };
  }
  if (trimmed.startsWith("./") || trimmed.startsWith("../") || trimmed.startsWith("/")) {
    if (trimmed.startsWith("//")) return { kind: "blocked" };
    return { kind: "local_file", path: trimmed };
  }

  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol === "https:" || parsed.protocol === "http:") {
      return { kind: "external", href: parsed.href };
    }
    if (parsed.protocol === "mailto:") {
      return { kind: "mailto", href: parsed.href };
    }
    return { kind: "blocked" };
  } catch {
    // スキームなし相対ファイルパスとして扱う（危険スキームの変種でないことを確認）。
    if (trimmed.includes(":")) return { kind: "blocked" };
    return { kind: "local_file", path: trimmed };
  }
}

export type ImageSourceClassification =
  | { kind: "external"; src: string }
  | { kind: "local"; path: string }
  | { kind: "blocked" };

/**
 * Markdown 画像ソースを分類する。
 * `javascript:` / `data:` / `vbscript:` / `blob:` / UNC パスは遮断する。
 */
export function classifyImageSource(rawSrc: string): ImageSourceClassification {
  const trimmed = rawSrc.trim().replace(/^\\\\\?\\(?=[a-z]:[\\/])/i, "");
  if (!trimmed || /[\u0000-\u001F\u007F]/.test(trimmed)) {
    return { kind: "blocked" };
  }
  if (trimmed.startsWith("\\\\") || trimmed.startsWith("//")) {
    return { kind: "blocked" };
  }

  const lower = trimmed.toLowerCase();
  if (lower.startsWith("file://")) {
    const localPath = decodeFileUrlPath(trimmed);
    return localPath ? { kind: "local", path: localPath } : { kind: "blocked" };
  }

  if (/^[A-Za-z]:[\\/]/.test(trimmed)) {
    return { kind: "local", path: trimmed };
  }

  if (trimmed.startsWith("./") || trimmed.startsWith("../") || trimmed.startsWith("/")) {
    return { kind: "local", path: trimmed };
  }

  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol === "https:" || parsed.protocol === "http:") {
      return { kind: "external", src: parsed.href };
    }
    return { kind: "blocked" };
  } catch {
    if (trimmed.includes(":")) return { kind: "blocked" };
    return { kind: "local", path: trimmed };
  }
}
