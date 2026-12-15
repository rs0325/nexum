import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { copyToClipboard } from "./clipboardFormatters";

export interface HtmlSandboxBlockProps {
  source: string;
  language: "html" | "css";
}

export const SANDBOX_CSP_CONTENT = "default-src 'none'; style-src 'unsafe-inline'; img-src data:;";

const CSP_META_TAG = `<meta http-equiv="Content-Security-Policy" content="${SANDBOX_CSP_CONTENT}">`;

function buildCssPreviewTemplate(source: string): string {
  const safeCss = source.replace(/<\/style/gi, "<\\/style");
  return [
    "<!doctype html>",
    "<html>",
    "<head>",
    '<meta charset="utf-8">',
    CSP_META_TAG,
    "<style>",
    "body { font-family: system-ui, sans-serif; margin: 12px; color: #18181b; }",
    safeCss,
    "</style>",
    "</head>",
    "<body>",
    '<div class="preview-sample">',
    "<h1>CSS Preview</h1>",
    "<p>Sample paragraph text for stylesheet preview.</p>",
    '<button type="button" class="btn">Button</button>',
    "</div>",
    "</body>",
    "</html>",
  ].join("\n");
}

/**
 * HTML/CSS スニペットを `DOMParser("text/html")` で構造解析し、
 * `<script>` / `<base>` / `<meta http-equiv="refresh">` / 既存 CSP メタを完全除去した上で
 * `doc.head` 先頭へ厳格 CSP メタを注入した安全な `srcDoc` へ変換する。
 */
export function buildSandboxedSrcDoc(source: string, language: "html" | "css"): string {
  if (language === "css") {
    return buildCssPreviewTemplate(source);
  }

  if (typeof DOMParser === "undefined") {
    return [
      "<!doctype html>",
      "<html>",
      "<head>",
      '<meta charset="utf-8">',
      CSP_META_TAG,
      "</head>",
      "<body></body>",
      "</html>",
    ].join("\n");
  }

  const parser = new DOMParser();
  const doc = parser.parseFromString(source, "text/html");

  // 全 `<script>`・`<base>` を除去する。
  for (const el of Array.from(doc.querySelectorAll("script, base"))) {
    el.remove();
  }

  // `<meta http-equiv="refresh">` および既存 `<meta http-equiv="content-security-policy">` を除去する。
  for (const meta of Array.from(doc.querySelectorAll("meta[http-equiv]"))) {
    const equiv = (meta.getAttribute("http-equiv") ?? "").trim().toLowerCase();
    if (equiv === "refresh" || equiv === "content-security-policy") {
      meta.remove();
    }
  }

  // `doc.head` を確実に確保し、先頭へ厳格 CSP メタを挿入する。
  let head = doc.head;
  if (!head) {
    head = doc.createElement("head");
    doc.documentElement.insertBefore(head, doc.documentElement.firstChild);
  }

  if (!head.querySelector("meta[charset]")) {
    const charsetMeta = doc.createElement("meta");
    charsetMeta.setAttribute("charset", "utf-8");
    head.insertBefore(charsetMeta, head.firstChild);
  }

  const cspMeta = doc.createElement("meta");
  cspMeta.setAttribute("http-equiv", "Content-Security-Policy");
  cspMeta.setAttribute("content", SANDBOX_CSP_CONTENT);
  head.insertBefore(cspMeta, head.firstChild);

  return `<!doctype html>\n${doc.documentElement.outerHTML}`;
}

/** HTML / CSS コードブロックを `<iframe sandbox="" referrerPolicy="no-referrer">` で安全プレビューする。 */
export function HtmlSandboxBlock({ source, language }: HtmlSandboxBlockProps) {
  const { t } = useTranslation();
  const [showSource, setShowSource] = useState(false);
  const [copied, setCopied] = useState(false);

  const srcDoc = useMemo(() => buildSandboxedSrcDoc(source, language), [source, language]);

  const handleCopy = async () => {
    const ok = await copyToClipboard(source);
    if (ok) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    }
  };

  return (
    <div className="rm-block rm-sandbox-block" data-rich-block={language}>
      <div className="rm-block-header">
        <span className="rm-block-lang mono">{language.toUpperCase()}</span>
        <div className="rm-block-actions">
          <button
            type="button"
            className="rm-action-btn"
            aria-pressed={showSource}
            onClick={() => setShowSource((prev) => !prev)}
          >
            <Icon name={showSource ? "eye" : "code"} />
            <span>{showSource ? t("richMessage.viewRendered") : t("richMessage.viewSource")}</span>
          </button>
          <button type="button" className="rm-action-btn" onClick={() => void handleCopy()}>
            <Icon name={copied ? "check" : "copy"} />
            <span>{t("richMessage.copyCode")}</span>
          </button>
        </div>
      </div>

      {showSource ? (
        <pre className="rm-code-pre">
          <code>{source}</code>
        </pre>
      ) : (
        <iframe
          className="rm-sandbox-iframe"
          title={`${language.toUpperCase()} preview`}
          sandbox=""
          referrerPolicy="no-referrer"
          srcDoc={srcDoc}
        />
      )}
    </div>
  );
}
