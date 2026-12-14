import {
  createElement,
  lazy,
  Suspense,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import { marked, type Token, type Tokens } from "marked";
import type { FsPreviewImageResult } from "@nexum/rpc-types";
import { Icon } from "../components/icons";
import { usePromptSettings, type MessageViewMode } from "../composer/promptSettingsStore";
import {
  classifyLinkUrl,
  copyToClipboard,
  extractTableData,
  markdownToPlainText,
  tableToCsv,
  tableToMarkdown,
} from "./clipboardFormatters";
import { CsvTableBlock } from "./CsvTableBlock";
import { HtmlSandboxBlock } from "./HtmlSandboxBlock";
import { LocalImagePreview } from "./LocalImagePreview";
import "./rich-message.css";

const MermaidBlock = lazy(() => import("./MermaidBlock"));

export interface RichMessageViewProps {
  text: string;
  running?: boolean;
  /** 略語ハイライト等の本文テキスト変換フック。コード・Mermaid・CSV・HTML ブロック内には適用しない。 */
  renderText?: (text: string) => ReactNode;
  /** ローカル画像 (`file:///` や相対/絶対パス) の Base64 プレビュー取得コールバック。 */
  previewImage?: (path: string) => Promise<FsPreviewImageResult>;
  /** 初期表示モードの上書き（未指定時は `promptSettingsStore.defaultMessageViewMode` に連動）。 */
  defaultMode?: MessageViewMode;
  className?: string;
}

function FileChipLink({ label, path }: { label: ReactNode; path: string }) {
  const [copied, setCopied] = useState(false);

  const handleCopy = async () => {
    const ok = await copyToClipboard(path);
    if (ok) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    }
  };

  return (
    <span className="rm-file-chip" data-local-file-path={path}>
      <Icon name="file" />
      <span className="rm-file-chip-label">{label}</span>
      <button
        type="button"
        className="rm-file-chip-copy"
        onClick={() => void handleCopy()}
        title={path}
        aria-label={path}
      >
        <Icon name={copied ? "check" : "copy"} />
      </button>
    </span>
  );
}

function GenericCodeBlock({ code, lang }: { code: string; lang: string }) {
  const { t } = useTranslation();
  const [copied, setCopied] = useState(false);

  const handleCopy = async () => {
    const ok = await copyToClipboard(code);
    if (ok) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    }
  };

  return (
    <div className="rm-block rm-code-block" data-rich-block="code">
      <div className="rm-block-header">
        <span className="rm-block-lang mono">{lang || "text"}</span>
        <div className="rm-block-actions">
          <button type="button" className="rm-action-btn" onClick={() => void handleCopy()}>
            <Icon name={copied ? "check" : "copy"} />
            <span>{t("richMessage.copyCode")}</span>
          </button>
        </div>
      </div>
      <pre className="rm-code-pre">
        <code>{code}</code>
      </pre>
    </div>
  );
}

function GfmTableBlock({
  token,
  renderInline,
}: {
  token: Tokens.Table;
  renderInline: (tokens: Token[] | undefined, keyPrefix: string) => ReactNode;
}) {
  const { t } = useTranslation();
  const [copiedKind, setCopiedKind] = useState<"md" | "csv" | null>(null);
  const { headers, rows } = useMemo(() => extractTableData(token), [token]);

  const handleCopyMarkdown = async () => {
    const ok = await copyToClipboard(tableToMarkdown(headers, rows));
    if (ok) {
      setCopiedKind("md");
      window.setTimeout(() => setCopiedKind((prev) => (prev === "md" ? null : prev)), 1500);
    }
  };

  const handleCopyCsv = async () => {
    const ok = await copyToClipboard(tableToCsv(headers, rows));
    if (ok) {
      setCopiedKind("csv");
      window.setTimeout(() => setCopiedKind((prev) => (prev === "csv" ? null : prev)), 1500);
    }
  };

  return (
    <div className="rm-block rm-gfm-table-block" data-rich-block="table">
      <div className="rm-block-header">
        <span className="rm-block-lang mono">TABLE</span>
        <div className="rm-block-actions">
          <button type="button" className="rm-action-btn" onClick={() => void handleCopyMarkdown()}>
            <Icon name={copiedKind === "md" ? "check" : "copy"} />
            <span>{t("richMessage.copyMarkdown")}</span>
          </button>
          <button type="button" className="rm-action-btn" onClick={() => void handleCopyCsv()}>
            <Icon name={copiedKind === "csv" ? "check" : "copy"} />
            <span>{t("richMessage.copyCsv")}</span>
          </button>
        </div>
      </div>
      <div className="rm-table-scroll">
        <table className="rm-table">
          <thead>
            <tr>
              {token.header.map((cell, colIdx) => (
                <th
                  key={colIdx}
                  style={token.align[colIdx] ? { textAlign: token.align[colIdx] ?? undefined } : undefined}
                >
                  {renderInline(cell.tokens, `th-${colIdx}`)}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {token.rows.map((row, rowIdx) => (
              <tr key={rowIdx}>
                {row.map((cell, colIdx) => (
                  <td
                    key={colIdx}
                    style={token.align[colIdx] ? { textAlign: token.align[colIdx] ?? undefined } : undefined}
                  >
                    {renderInline(cell.tokens, `td-${rowIdx}-${colIdx}`)}
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}

/**
 * GitHub 風リッチプレビュー。
 * `marked.lexer()` の GFM AST から Pure React 要素のみを生成し、`dangerouslySetInnerHTML` を一切使用しない。
 */
export function RichMessageView({
  text,
  running = false,
  renderText,
  previewImage,
  defaultMode,
  className,
}: RichMessageViewProps) {
  const { t } = useTranslation();
  const promptSettings = usePromptSettings();
  const [modeOverride, setModeOverride] = useState<MessageViewMode | null>(null);
  const [copiedKind, setCopiedKind] = useState<"md" | "text" | null>(null);

  const activeMode: MessageViewMode =
    modeOverride ?? defaultMode ?? promptSettings.defaultMessageViewMode;

  const tokens = useMemo(() => {
    if (activeMode === "raw") return [] as Token[];
    return marked.lexer(text, { gfm: true, breaks: false });
  }, [text, activeMode]);

  const applyTextNode = (value: string): ReactNode => {
    return renderText ? renderText(value) : value;
  };

  const renderInlineTokens = (
    inlineTokens: Token[] | undefined,
    keyPrefix: string,
  ): ReactNode => {
    if (!inlineTokens || inlineTokens.length === 0) return null;

    return inlineTokens.map((token, idx) => {
      const key = `${keyPrefix}-${idx}`;
      switch (token.type) {
        case "text": {
          const textToken = token as Tokens.Text;
          if (textToken.tokens && textToken.tokens.length > 0) {
            return (
              <span key={key}>{renderInlineTokens(textToken.tokens, key)}</span>
            );
          }
          return <span key={key}>{applyTextNode(textToken.text)}</span>;
        }
        case "escape":
          return <span key={key}>{applyTextNode((token as Tokens.Escape).text)}</span>;
        case "strong":
          return (
            <strong key={key}>
              {renderInlineTokens((token as Tokens.Strong).tokens, key)}
            </strong>
          );
        case "em":
          return (
            <em key={key}>
              {renderInlineTokens((token as Tokens.Em).tokens, key)}
            </em>
          );
        case "del":
          return (
            <del key={key}>
              {renderInlineTokens((token as Tokens.Del).tokens, key)}
            </del>
          );
        case "codespan":
          // インラインコードには辞書ハイライトを一切適用しない。
          return (
            <code key={key} className="rm-inline-code">
              {(token as Tokens.Codespan).text}
            </code>
          );
        case "br":
          return <br key={key} />;
        case "link": {
          const link = token as Tokens.Link;
          const classified = classifyLinkUrl(link.href);
          const children =
            link.tokens && link.tokens.length > 0
              ? renderInlineTokens(link.tokens, key)
              : link.text;

          if (classified.kind === "external") {
            return (
              <a
                key={key}
                href={classified.href}
                title={link.title ?? undefined}
                target="_blank"
                rel="noopener noreferrer"
                className="rm-link"
              >
                {children}
              </a>
            );
          }
          if (classified.kind === "mailto") {
            return (
              <a key={key} href={classified.href} title={link.title ?? undefined} className="rm-link">
                {children}
              </a>
            );
          }
          if (classified.kind === "local_file") {
            return <FileChipLink key={key} label={children} path={classified.path} />;
          }
          return (
            <span key={key} className="rm-blocked-link" data-blocked-link="true">
              {children}
            </span>
          );
        }
        case "image": {
          const image = token as Tokens.Image;
          return (
            <LocalImagePreview
              key={key}
              src={image.href}
              alt={image.text}
              previewImage={previewImage}
            />
          );
        }
        case "html":
          // 生 HTML は必ずエスケープ済みテキストとして描画する。
          return <span key={key}>{(token as Tokens.HTML).text}</span>;
        default:
          return "raw" in token && typeof token.raw === "string" ? (
            <span key={key}>{applyTextNode(token.raw)}</span>
          ) : null;
      }
    });
  };

  const renderBlockTokens = (blockTokens: Token[], keyPrefix: string): ReactNode => {
    return blockTokens.map((token, idx) => {
      const key = `${keyPrefix}-${idx}`;
      switch (token.type) {
        case "space":
          return null;
        case "heading": {
          const heading = token as Tokens.Heading;
          const depth = Math.min(6, Math.max(1, heading.depth));
          return createElement(
            `h${depth}`,
            { key, className: `rm-heading rm-h${depth}` },
            renderInlineTokens(heading.tokens, key),
          );
        }
        case "paragraph": {
          const paragraph = token as Tokens.Paragraph;
          return (
            <p key={key} className="rm-paragraph">
              {renderInlineTokens(paragraph.tokens, key)}
            </p>
          );
        }
        case "text": {
          const textToken = token as Tokens.Text;
          if (textToken.tokens && textToken.tokens.length > 0) {
            return <span key={key}>{renderInlineTokens(textToken.tokens, key)}</span>;
          }
          return <span key={key}>{applyTextNode(textToken.text)}</span>;
        }
        case "blockquote": {
          const quote = token as Tokens.Blockquote;
          return (
            <blockquote key={key} className="rm-blockquote">
              {renderBlockTokens(quote.tokens, key)}
            </blockquote>
          );
        }
        case "hr":
          return <hr key={key} className="rm-hr" />;
        case "list": {
          const list = token as Tokens.List;
          const items = list.items.map((item, itemIdx) => {
            const itemKey = `${key}-li-${itemIdx}`;
            return (
              <li key={itemKey} className={item.task ? "rm-task-item" : undefined}>
                {item.task && (
                  <input
                    type="checkbox"
                    className="rm-task-checkbox"
                    checked={Boolean(item.checked)}
                    readOnly
                    disabled
                    aria-label={item.checked ? "completed" : "incomplete"}
                  />
                )}
                <div className="rm-list-item-body">
                  {renderBlockTokens(item.tokens, itemKey)}
                </div>
              </li>
            );
          });
          if (list.ordered) {
            return (
              <ol
                key={key}
                className="rm-list rm-list-ordered"
                start={typeof list.start === "number" ? list.start : undefined}
              >
                {items}
              </ol>
            );
          }
          return (
            <ul key={key} className="rm-list rm-list-unordered">
              {items}
            </ul>
          );
        }
        case "table": {
          const table = token as Tokens.Table;
          return (
            <GfmTableBlock
              key={key}
              token={table}
              renderInline={renderInlineTokens}
            />
          );
        }
        case "code": {
          const codeToken = token as Tokens.Code;
          const lang = (codeToken.lang ?? "").trim().split(/\s+/)[0]?.toLowerCase() ?? "";
          if (lang === "mermaid") {
            // ストリーミング中でフェンスが閉じていない場合は待機表示にする。
            const isLast = idx === blockTokens.length - 1;
            const rawTrimmed = codeToken.raw.trimEnd();
            const isUnclosedFence = running && isLast && !/(?:```|~~~)\s*$/.test(rawTrimmed);
            return (
              <Suspense
                key={key}
                fallback={
                  <div className="rm-block rm-mermaid-block">
                    <p className="muted">{t("richMessage.mermaidPending")}</p>
                  </div>
                }
              >
                <MermaidBlock source={codeToken.text} streaming={isUnclosedFence} />
              </Suspense>
            );
          }
          if (lang === "csv" || lang === "tsv") {
            return <CsvTableBlock key={key} source={codeToken.text} format={lang} />;
          }
          if (lang === "html" || lang === "css") {
            return <HtmlSandboxBlock key={key} source={codeToken.text} language={lang} />;
          }
          return <GenericCodeBlock key={key} code={codeToken.text} lang={lang} />;
        }
        case "html":
          // 生 HTML ブロックも決して評価せず文字列として安全表示する。
          return (
            <pre key={key} className="rm-raw-html-text">
              {(token as Tokens.HTML).text}
            </pre>
          );
        default:
          return "raw" in token && typeof token.raw === "string" ? (
            <p key={key} className="rm-paragraph">
              {applyTextNode(token.raw)}
            </p>
          ) : null;
      }
    });
  };

  const handleCopyMarkdown = async () => {
    const ok = await copyToClipboard(text);
    if (ok) {
      setCopiedKind("md");
      window.setTimeout(() => setCopiedKind((prev) => (prev === "md" ? null : prev)), 1500);
    }
  };

  const handleCopyPlainText = async () => {
    const plain = markdownToPlainText(text);
    const ok = await copyToClipboard(plain);
    if (ok) {
      setCopiedKind("text");
      window.setTimeout(() => setCopiedKind((prev) => (prev === "text" ? null : prev)), 1500);
    }
  };

  const toggleMode = () => {
    setModeOverride(activeMode === "preview" ? "raw" : "preview");
  };

  return (
    <div
      className={className ? `rm-root ${className}` : "rm-root"}
      data-rich-message-root="true"
      data-view-mode={activeMode}
    >
      <div className="rm-toolbar">
        <button
          type="button"
          className="rm-action-btn"
          aria-pressed={activeMode === "raw"}
          onClick={toggleMode}
        >
          <Icon name={activeMode === "preview" ? "code" : "eye"} />
          <span>
            {activeMode === "preview" ? t("richMessage.rawMode") : t("richMessage.previewMode")}
          </span>
        </button>
        <button type="button" className="rm-action-btn" onClick={() => void handleCopyMarkdown()}>
          <Icon name={copiedKind === "md" ? "check" : "copy"} />
          <span>{t("richMessage.copyMarkdown")}</span>
        </button>
        <button type="button" className="rm-action-btn" onClick={() => void handleCopyPlainText()}>
          <Icon name={copiedKind === "text" ? "check" : "copy"} />
          <span>{t("richMessage.copyText")}</span>
        </button>
      </div>

      {activeMode === "raw" ? (
        <pre className="rm-raw-pre">{text}</pre>
      ) : (
        <div className="rm-body">{renderBlockTokens(tokens, "blk")}</div>
      )}
    </div>
  );
}
