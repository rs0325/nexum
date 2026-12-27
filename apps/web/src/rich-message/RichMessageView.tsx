import {
  createContext,
  Fragment,
  startTransition,
  createElement,
  lazy,
  memo,
  useDeferredValue,
  Suspense,
  useCallback,
  useContext,
  useMemo,
  useState,
  type MouseEvent as ReactMouseEvent,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { marked, type Token, type Tokens } from "marked";
import type { FsPreviewImageResult } from "@nexum/rpc-types";
import { ContextMenu, type ContextMenuItem } from "../components/ContextMenu";
import { Icon } from "../components/icons";
import { usePromptSettings, type MessageViewMode } from "../composer/promptSettingsStore";
import { isPeerScopedId } from "../core-store/coreStore";
import type { RpcCaller } from "../daemon-client";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { HighlightedCodeBlock } from "../syntax/syntaxHighlighter";
import {
  copyFileToClipboard,
  desktopPlatform,
  downloadWorkspaceFile,
  executeFile,
  isExecutablePath,
  isImageViewerPath,
  openImageInViewer,
  isDesktopShellAvailable,
  openExternalUrl,
  openFileWith,
  openLocalHtmlInBrowser,
  revealInExplorer,
} from "../desktop-shell";
import { classifyFileKind } from "../file-viewer/fileKind";
import {
  baseName,
  detectFilePathText,
  isHtmlPath,
  parseLinkTarget,
  resolveWorkspacePath,
  toRelativePath,
  type FileLinkTarget,
} from "../file-viewer/fileLinkParser";
import {
  classifyImageSource,
  copyToClipboard,
  extractTableData,
  markdownToPlainText,
  tableToCsv,
  tableToMarkdown,
} from "./clipboardFormatters";
import { CsvTableBlock } from "./CsvTableBlock";
import { HtmlSandboxBlock } from "./HtmlSandboxBlock";
import { NativeFileIcon } from "../components/NativeFileIcon";
import { LocalImagePreview, VIDEO_PATH } from "./LocalImagePreview";
import "./rich-message.css";
import { COMPACT, INITIAL, SAFE, exceedsSafeSize, messageWindow, plainChunks } from "./messageWindow";

const MermaidBlock = lazy(() => import("./MermaidBlock"));

const MAX_LEX_CACHE_ENTRIES = 512;
const MAX_LEX_CACHE_TEXT_LENGTH = 200_000;
const MAX_LEX_CACHE_TOTAL_CHARS = 4_000_000;
const markdownLexCache = new Map<string, Token[]>();
let markdownLexCacheChars = 0;

/**
 * 確定済み Markdown の `marked.lexer` 結果を件数・総文字数の上限付き LRU キャッシュで再利用する。
 * ストリーミング中（`cacheable === false`）や極端に長い本文はキャッシュを汚さないため除外する。
 */
function lexMarkdown(text: string, cacheable: boolean): Token[] {
  if (!cacheable || text.length > MAX_LEX_CACHE_TEXT_LENGTH) {
    return marked.lexer(text, { gfm: true, breaks: true });
  }
  const cached = markdownLexCache.get(text);
  if (cached !== undefined) {
    markdownLexCache.delete(text);
    markdownLexCache.set(text, cached);
    return cached;
  }
  const tokens = marked.lexer(text, { gfm: true, breaks: true });
  while (
    markdownLexCache.size >= MAX_LEX_CACHE_ENTRIES ||
    (markdownLexCache.size > 0 && markdownLexCacheChars + text.length > MAX_LEX_CACHE_TOTAL_CHARS)
  ) {
    const oldestKey = markdownLexCache.keys().next().value;
    if (oldestKey === undefined) break;
    markdownLexCache.delete(oldestKey);
    markdownLexCacheChars -= oldestKey.length;
  }
  markdownLexCache.set(text, tokens);
  markdownLexCacheChars += text.length;
  return tokens;
}

/** テスト用に Markdown 字句解析キャッシュを初期化する。 */
export function clearMarkdownLexCache(): void {
  markdownLexCache.clear();
  markdownLexCacheChars = 0;
}

export interface RichMessageViewProps {
  compact?: boolean;
  /** 本文を描画するたびに、断片間で注釈数を共有する変換関数を作る。 */
  createAnnotator?: () => (text: string) => ReactNode;
  text: string;
  running?: boolean;
  /** 略語ハイライト等の本文テキスト変換フック。コード・Mermaid・CSV・HTML ブロック内には適用しない。 */
  renderText?: (text: string, running: boolean) => ReactNode;
  /** ローカル画像 (`file:///` や相対/絶対パス) の Base64 プレビュー取得コールバック。 */
  previewImage?: (path: string) => Promise<FsPreviewImageResult>;
  /** 初期表示モードの上書き（未指定時は `promptSettingsStore.defaultMessageViewMode` に連動）。 */
  defaultMode?: MessageViewMode;
  /** 指定時は親が表示モードを管理する。 */
  mode?: MessageViewMode;
  showToolbar?: boolean;
  className?: string;
}

/** メッセージ内の URL・ファイル参照をアプリ内ビューアや外部アプリへ振り分けるための接続情報。 */
export interface LinkActionContextValue {
  rpc?: RpcCaller;
  workspaceId?: string;
  /** 相対パス解決・相対パスコピーの基準となるワークスペース / Worktree ルート。 */
  workspaceRoot?: string;
  sessionId?: string;
  remoteSession?: boolean;
  /** ファイルパスに応じて同一実行先の別登録済みワークスペースへスコープを自動解決する。 */
  resolveFileScope?: (path: string) => { workspaceId: string; sessionId?: string; workspaceRoot?: string };
  /** ファイル参照の左クリック（インアプリファイルビューア起動）。 */
  onOpenFile?: (target: FileLinkTarget) => void;
  /** URL の左クリック（統合ブラウザー起動）。未指定時は従来どおり新規タブで開く。 */
  onOpenUrl?: (url: string) => void;
  /** ローカル `.html` / `.htm` を統合ブラウザーで開く。 */
  onOpenHtmlInBrowser?: (target: FileLinkTarget) => void;
}

/** 未提供時、リンクは従来どおり新規タブ・コピー専用チップとして動作する。 */
export const LinkActionContext = createContext<LinkActionContextValue | null>(null);

type ReportError = (error: unknown, fallbackKey?: string) => void;

function revealLabel(t: TFunction): string {
  const platform = desktopPlatform();
  if (platform === "macos") return t("linkMenu.revealInFinder");
  if (platform === "linux") return t("linkMenu.revealInFileManager");
  return t("linkMenu.revealInExplorer");
}

/** URL 右クリックメニュー（統合ブラウザー / デフォルトブラウザー / リンクコピー）。 */
export function buildUrlMenuItems(
  url: string,
  ctx: LinkActionContextValue,
  t: TFunction,
  report: ReportError,
): ContextMenuItem[] {
  return [
    {
      id: "open-integrated",
      label: t("linkMenu.openInIntegratedBrowser"),
      icon: "eye",
      disabled: !ctx.onOpenUrl,
      onSelect: () => ctx.onOpenUrl?.(url),
    },
    {
      id: "open-default",
      label: t("linkMenu.openInDefaultBrowser"),
      icon: "send",
      onSelect: () => void openExternalUrl(url).catch(report),
    },
    {
      id: "copy-link",
      label: t("linkMenu.copyLink"),
      icon: "copy",
      onSelect: () => void copyToClipboard(url),
    },
  ];
}

/** `scratch/<session_id>/...` 形式の相対 Scratch パスか判定する（Rust 側で解決するため workspaceRoot を前置しない）。 */
function isSessionScratchRelativePath(rawPath: string, sessionId?: string): boolean {
  if (!sessionId) return false;
  const normalized = rawPath.replace(/\\/g, "/").replace(/^(?:\.\/)+/, "");
  const safeSession = sessionId.replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 64);
  return normalized.startsWith(`scratch/${sessionId}/`) || normalized.startsWith(`scratch/${safeSession}/`);
}

/** 本文リンク、ツリー、タブの共通ファイルメニュー。 */
export function buildFileMenuItems(
  target: FileLinkTarget & { directory?: boolean },
  ctx: LinkActionContextValue,
  t: TFunction,
  report: ReportError,
): ContextMenuItem[] {
  const resolved = ctx.resolveFileScope?.(target.path);
  const workspaceId = resolved?.workspaceId ?? ctx.workspaceId;
  const workspaceRoot = resolved ? resolved.workspaceRoot : ctx.workspaceRoot;
  const sessionId = resolved ? resolved.sessionId : ctx.sessionId;
  const normalizedScratch = isSessionScratchRelativePath(target.path, sessionId)
    ? target.path.replace(/\\/g, "/").replace(/^(?:\.\/)+/, "")
    : null;
  const fullPath = normalizedScratch ?? resolveWorkspacePath(target.path, workspaceRoot);
  // ピアのファイルは自端末に無いため、外部エディタ・エクスプローラー・既定ブラウザーでは開かせない。
  const desktopReady = isDesktopShellAvailable() && Boolean(workspaceId) && !isPeerScopedId(workspaceId) && !ctx.remoteSession;
  const scope = workspaceId ? { workspaceId, ...(sessionId ? { sessionId } : {}), path: fullPath } : null;
  const items: ContextMenuItem[] = [
    {
      id: "open-vscode",
      label: t("linkMenu.openInVsCode"),
      icon: "code",
      disabled: !desktopReady,
      onSelect: () => {
        if (!scope) return;
        void openFileWith({
          ...scope,
          editor: "vscode",
          ...(target.startLine ? { line: target.startLine } : {}),
          ...(target.column ? { column: target.column } : {}),
        }).catch(report);
      },
    },
    {
      id: "reveal",
      label: revealLabel(t),
      icon: "folder",
      disabled: !desktopReady,
      onSelect: () => {
        if (scope) void revealInExplorer(scope).catch(report);
      },
    },
    {
      id: "download",
      label: t("linkMenu.download"),
      icon: "import",
      disabled: !ctx.rpc || !workspaceId,
      onSelect: () => {
        if (!ctx.rpc || !workspaceId) return;
        void downloadWorkspaceFile(ctx.rpc, {
          workspace_id: workspaceId,
          ...(sessionId ? { session_id: sessionId } : {}),
          path: fullPath,
        }).catch(report);
      },
    },
    {
      id: "copy-file",
      label: t("linkMenu.copyFile"),
      icon: "copy",
      disabled: !desktopReady,
      onSelect: () => {
        if (desktopReady && scope) void copyFileToClipboard(scope).catch((error) => report(error, "linkMenu.copyFailed"));
      },
    },
    {
      id: "copy-name",
      label: t("linkMenu.copyName"),
      icon: "copy",
      onSelect: () => void copyToClipboard(baseName(target.path)).then((copied) => {
        if (!copied) report(null, "linkMenu.copyFailed");
      }),
    },
    {
      id: "copy-relative",
      label: t("linkMenu.copyRelativePath"),
      icon: "copy",
      onSelect: () => void copyToClipboard(toRelativePath(target.path, workspaceRoot)),
    },
    {
      id: "copy-full",
      label: t("linkMenu.copyFullPath"),
      icon: "copy",
      onSelect: () => void copyToClipboard(fullPath),
    },
  ];
  if (!target.directory && isImageViewerPath(fullPath, target.directory)) {
    const platform = desktopPlatform();
    items.unshift({
      id: "open-image-viewer",
      label: t(platform === "macos" ? "linkMenu.openInPreview"
        : platform === "linux" ? "linkMenu.openInImageViewer" : "linkMenu.openInPhotos"),
      icon: "image",
      disabled: !desktopReady || !scope,
      onSelect: () => {
        if (scope) void openImageInViewer(scope).catch((error) => report(error, "linkMenu.openImageFailed"));
      },
    });
  }
  if (scope && isExecutablePath(fullPath, desktopPlatform(), target.directory)) {
    items.unshift({
      id: "execute",
      label: t("linkMenu.execute"),
      disabled: !desktopReady,
      onSelect: () => void executeFile(scope).catch((error) => report(error, "linkMenu.executeFailed")),
    });
  }
  if (target.directory) return items.filter((item) => item.id !== "open-vscode" && item.id !== "download");
  if (isHtmlPath(target.path)) {
    items.push(
      { type: "separator", id: "html-sep" },
      {
        id: "html-integrated",
        label: t("linkMenu.openInIntegratedBrowser"),
        icon: "eye",
        disabled: !ctx.onOpenHtmlInBrowser,
        onSelect: () => ctx.onOpenHtmlInBrowser?.({ ...target, path: fullPath }),
      },
      {
        id: "html-default",
        label: t("linkMenu.openInDefaultBrowser"),
        icon: "send",
        disabled: !desktopReady,
        onSelect: () => {
          if (scope) void openLocalHtmlInBrowser(scope).catch(report);
        },
      },
    );
  }
  return items;
}

interface MenuState {
  x: number;
  y: number;
  items: ContextMenuItem[];
}

export function FileChipLink({
  label,
  path,
  directory,
  onOpen,
  onContextMenu,
}: {
  label: ReactNode;
  path: string;
  directory?: boolean;
  onOpen?: () => void;
  onContextMenu?: (event: ReactMouseEvent) => void;
}) {
  const [copied, setCopied] = useState(false);

  const ctx = useContext(LinkActionContext);
  const icon = <NativeFileIcon path={path} directory={directory} remote={ctx?.remoteSession || isPeerScopedId(ctx?.workspaceId)} />;
  const handleCopy = async () => {
    const ok = await copyToClipboard(path);
    if (ok) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    }
  };

  return (
    <span
      className="rm-file-chip"
      data-local-file-path={path}
      data-file-kind={classifyFileKind(path, { isDir: directory })}
      onContextMenu={onContextMenu}
    >
      {onOpen ? (
        <button type="button" className="rm-file-chip-label rm-file-chip-open" onClick={onOpen} title={path}>
          {icon}{label}
        </button>
      ) : (
        <span className="rm-file-chip-label" title={path}>{icon}{label}</span>
      )}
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

function GenericCodeBlock({ code, lang, running }: { code: string; lang: string; running: boolean }) {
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
        <HighlightedCodeBlock code={code} language={lang} running={running} />
      </pre>
    </div>
  );
}

function GfmTableBlock({
  token,
  header,
  cells,
}: {
  token: Tokens.Table;
  header: ReactNode[];
  cells: ReactNode[][];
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
              {header.map((cell, colIdx) => (
                <th
                  key={colIdx}
                  style={token.align[colIdx] ? { textAlign: token.align[colIdx] ?? undefined } : undefined}
                >
                  {cell}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {cells.map((row, rowIdx) => (
              <tr key={rowIdx}>
                {row.map((cell, colIdx) => (
                  <td
                    key={colIdx}
                    style={token.align[colIdx] ? { textAlign: token.align[colIdx] ?? undefined } : undefined}
                  >
                    {cell}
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

function useMessageWindow(text: string, {
  running = false, compact = false, raw = false,
}: { running?: boolean; compact?: boolean; raw?: boolean }) {
  const [step, setStep] = useState(0);
  const initial = compact ? COMPACT : INITIAL;
  const view = useMemo(() => {
    const limit = {
      chars: Math.min(SAFE.chars, initial.chars + step * 24_000),
      lines: Math.min(SAFE.lines, initial.lines + step * 400),
    };
    const chunked = (raw || step === Infinity) && exceedsSafeSize(text);
    if (raw || chunked) {
      const chunks = chunked ? plainChunks(text) : [text];
      return {
        body: "", chars: 0, lines: 0,
        plain: chunked ? (
          <div className="rm-raw-pre">
            {chunks.map((chunk, i) => <pre key={i} className="rm-chunk">{chunk}</pre>)}
          </div>
        ) : <pre className="rm-raw-pre">{text}</pre>,
      };
    }
    return { ...messageWindow(text, limit, running, true), plain: null };
  }, [text, initial, step, running, raw]);
  const controls = view.chars > 0 && (
    <ExpansionControls chars={view.chars} lines={view.lines} step={step} setStep={setStep} />
  );
  return { ...view, controls };
}

function ExpansionControls({ chars, lines, step, setStep }: {
  chars: number;
  lines: number;
  step: number;
  setStep: (step: number) => void;
}) {
  const { i18n } = useTranslation();
  const ja = i18n.resolvedLanguage === "ja";
  return (
    <div className="rm-block-actions">
      <span className="muted">{ja ? `残り ${chars} 文字・${lines} 行` : `${chars} characters, ${lines} lines remaining`}</span>
      {step < 4 && (
        <button type="button" className="rm-action-btn" onClick={() => startTransition(() => setStep(step + 1))}>
          {ja ? "続きを表示" : "Show more"}
        </button>
      )}
      <button type="button" className="rm-action-btn" onClick={() => startTransition(() => setStep(Infinity))}>
        {ja ? "全文を表示" : "Show all"}
      </button>
    </div>
  );
}

export function UserMessageBody(props: Pick<RichMessageViewProps, "text" | "mode" | "previewImage">) {
  return <RichMessageView {...props} defaultMode="preview" showToolbar={false} className="message-body" />;
}

export function useLinkMenu(linkActions: LinkActionContextValue | null) {
  const { t } = useTranslation();
  const [menu, setMenu] = useState<MenuState | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const closeMenu = useCallback(() => setMenu(null), []);

  const reportError = (error: unknown, fallbackKey?: string) => {
    setActionError(formatUserErrorMessage(error, fallbackKey));
  };

  const openMenu = (event: ReactMouseEvent, items: ContextMenuItem[]) => {
    event.preventDefault();
    event.stopPropagation();
    setActionError(null);
    setMenu({ x: event.clientX, y: event.clientY, items });
  };

  const fileHandlers = (target: FileLinkTarget, directory = false) => {
    if (!linkActions) return {};
    return {
      onOpen: linkActions.onOpenFile ? () => linkActions.onOpenFile?.(target) : undefined,
      onContextMenu: (event: ReactMouseEvent) =>
        openMenu(event, buildFileMenuItems(directory ? { ...target, directory } : target, linkActions, t, reportError)),
    };
  };

  const overlay = (
    <>
      {actionError && (
        <div className="rm-link-action-error">
          <span role="alert">{actionError}</span>
          <button
            type="button"
            className="rm-link-action-error-close"
            aria-label={t("common.close")}
            onClick={() => setActionError(null)}
          >
            ×
          </button>
        </div>
      )}
      {menu && (
        <ContextMenu open x={menu.x} y={menu.y} items={menu.items} onClose={closeMenu} />
      )}
    </>
  );
  return { fileHandlers, openMenu, reportError, overlay };
}

/**
 * GitHub 風リッチプレビュー。
 * `marked.lexer()` の GFM AST から Pure React 要素のみを生成し、`dangerouslySetInnerHTML` を一切使用しない。
 */
export const RichMessageView = memo(function RichMessageView({
  compact,
  createAnnotator,
  text,
  running = false,
  renderText,
  previewImage,
  defaultMode,
  mode,
  showToolbar = true,
  className,
}: RichMessageViewProps) {
  const { t } = useTranslation();
  const promptSettings = usePromptSettings();
  const [modeOverride, setModeOverride] = useState<MessageViewMode | null>(null);
  const [copiedKind, setCopiedKind] = useState<"md" | "text" | null>(null);
  const linkActions = useContext(LinkActionContext);
  const { fileHandlers, openMenu, reportError, overlay } = useLinkMenu(linkActions);

  const renderMedia = (key: string, src: string, alt?: string) => {
    const source = classifyImageSource(src);
    const handlers = source.kind === "local" ? fileHandlers({ path: source.path }) : {};
    return (
      <LocalImagePreview
        key={key}
        src={src}
        alt={alt}
        previewImage={previewImage}
        onOpenInFileViewer={handlers.onOpen}
        onContextMenu={handlers.onContextMenu}
      />
    );
  };

  const activeMode: MessageViewMode =
    mode ?? modeOverride ?? defaultMode ?? promptSettings.defaultMessageViewMode;

  const deferredText = useDeferredValue(text);
  const view = useMessageWindow(running ? deferredText : text, { running, compact, raw: activeMode === "raw" });
  const markdown = view.body;
  const tokens = useMemo(() => {
    if (!markdown) return [] as Token[];
    return lexMarkdown(markdown, !running);
  }, [markdown, activeMode, running]);

  function renderBody() {
    const annotate = createAnnotator?.();
    const applyTextNode = (value: string): ReactNode => {
      return annotate ? annotate(value) : renderText ? renderText(value, running) : value;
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
            if (inlineTokens.length === 1 && VIDEO_PATH.test(textToken.text) && !/\s/.test(textToken.text)
              && parseLinkTarget(textToken.text).kind === "file") {
              return renderMedia(key, textToken.text);
            }
            if (textToken.tokens && textToken.tokens.length > 0) {
              return (
                <span key={key}>{renderInlineTokens(textToken.tokens, key)}</span>
              );
            }
            return annotate || renderText
              ? <Fragment key={key}>{applyTextNode(textToken.text)}</Fragment>
              : textToken.text;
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
          case "codespan": {
            // インラインコードには辞書ハイライトを一切適用しない。
            const codeText = (token as Tokens.Codespan).text;
            const fileTarget = linkActions?.onOpenFile ? detectFilePathText(codeText) : null;
            if (fileTarget) {
              const handlers = fileHandlers(fileTarget);
              return (
                <code
                  key={key}
                  className="rm-inline-code rm-inline-file-link"
                  role="link"
                  tabIndex={0}
                  data-local-file-path={fileTarget.path}
                  data-file-kind={classifyFileKind(fileTarget.path)}
                  onClick={handlers.onOpen}
                  onKeyDown={(event) => {
                    if (event.key !== "Enter") return;
                    event.preventDefault();
                    handlers.onOpen?.();
                  }}
                  onContextMenu={handlers.onContextMenu}
                >
                  {codeText}
                </code>
              );
            }
            return (
              <code key={key} className="rm-inline-code">
                {codeText}
              </code>
            );
          }
          case "br":
            return <br key={key} />;
          case "link": {
            const link = token as Tokens.Link;
            const classified = parseLinkTarget(link.href);
            const children =
              link.tokens && link.tokens.length > 0
                ? renderInlineTokens(link.tokens, key)
                : link.text;

            if (classified.kind === "url") {
              const href = classified.href;
              return (
                <a
                  key={key}
                  href={href}
                  title={link.title ?? undefined}
                  target="_blank"
                  rel="noopener noreferrer"
                  className="rm-link"
                  onClick={
                    linkActions?.onOpenUrl
                      ? (event) => {
                          event.preventDefault();
                          linkActions.onOpenUrl?.(href);
                        }
                      : undefined
                  }
                  onContextMenu={
                    linkActions
                      ? (event) => openMenu(event, buildUrlMenuItems(href, linkActions, t, reportError))
                      : undefined
                  }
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
            if (classified.kind === "file") {
              if (inlineTokens.length === 1 && VIDEO_PATH.test(classified.target.path)) {
                return renderMedia(key, classified.target.path, link.text);
              }
              return (
                <FileChipLink
                  key={key}
                  label={children}
                  path={classified.target.path}
                  {...fileHandlers(classified.target)}
                />
              );
            }
            return (
              <span key={key} className="rm-blocked-link" data-blocked-link="true">
                {children}
              </span>
            );
          }
          case "image": {
            const image = token as Tokens.Image;
            return renderMedia(key, image.href, image.text);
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
      const blocks: (Token | Token[])[] = [];
      for (const token of blockTokens) {
        if (token.type === "space") continue;
        if (token.type === "paragraph") {
          const content = (token as Tokens.Paragraph).tokens.filter((part) =>
            part.type !== "br" && !(part.type === "text" && !part.raw.trim())
            && !(part.type === "html" && /^<br\s*\/?>$/i.test(part.raw)));
          if (content.length && content.every((part) => {
            if (part.type === "image") return true;
            const path = part.type === "link" ? (part as Tokens.Link).href
              : part.type === "text" && !/\s/.test(part.raw) ? part.raw : "";
            return VIDEO_PATH.test(path) && parseLinkTarget(path).kind === "file";
          })) {
            const previous = blocks.at(-1);
            if (Array.isArray(previous)) previous.push(...content);
            else blocks.push(content);
            continue;
          }
        }
        blocks.push(token);
      }
      return blocks.map((token, idx) => {
        const key = `${keyPrefix}-${idx}`;
        if (Array.isArray(token)) {
          return (
            <div key={key} className="rm-media-grid">
              {token.map((part, i) => renderInlineTokens([part], key + "-" + i))}
            </div>
          );
        }
        switch (token.type) {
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
                header={table.header.map((cell, col) => renderInlineTokens(cell.tokens, `th-${col}`))}
                cells={table.rows.map((row, i) => row.map((cell, col) => renderInlineTokens(cell.tokens, `td-${i}-${col}`)))}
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
            return <GenericCodeBlock key={key} code={codeToken.text} lang={lang} running={running} />;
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

    return renderBlockTokens(tokens, "blk");
  }

  const rendered = useMemo(renderBody, [tokens, running, createAnnotator, renderText, previewImage, linkActions, t]);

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
      {showToolbar && (
        <div className="rm-toolbar">
          <button
            type="button"
            className="rm-action-btn"
            aria-pressed={activeMode === "raw"}
            disabled={mode !== undefined}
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
      )}
      {running && view.controls}
      {view.plain ?? <div className="rm-body">{rendered}</div>}
      {!running && view.controls}
      {overlay}
    </div>
  );
});
