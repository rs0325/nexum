import type { FsListDirEntry, FsReadFileResult } from "@nexum/rpc-types";
import { useCallback, useEffect, useMemo, useRef, useState, type MouseEvent as ReactMouseEvent } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { ContextMenu, type ContextMenuItem } from "../components/ContextMenu";
import { Icon } from "../components/icons";
import { isPeerScopedId } from "../core-store/coreStore";
import type { RpcCaller } from "../daemon-client";
import {
  desktopPlatform,
  detectEditors,
  downloadWorkspaceFile,
  isDesktopShellAvailable,
  openFileWith,
  openLocalHtmlInBrowser,
  revealInExplorer,
} from "../desktop-shell";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { formatCombo, matchesKeybind, useKeybindStore } from "../keybindings/keybindStore";
import { OpenViewsSidebar, type OpenViewsSidebarProps } from "../open-views/OpenViewsSidebar";
import { copyToClipboard } from "../rich-message/clipboardFormatters";
import { buildSandboxedSrcDoc } from "../rich-message/HtmlSandboxBlock";
import { buildFileMenuItems, LinkActionContext, RichMessageView } from "../rich-message/RichMessageView";
import { mediaBlob, VIDEO_MIMES } from "../rich-message/LocalImagePreview";
import { tokenizeCodeLinesAsync, type SyntaxLineTokens } from "../syntax/highlightBridge";
import { FileTreePane, type RevealRequest } from "./FileTreePane";
import { classifyFileKind } from "./fileKind";
import {
  baseName,
  comparable,
  isHtmlPath,
  resolveWorkspacePath,
  toRelativePath,
  type FileLinkTarget,
} from "./fileLinkParser";
import { EditorIcon, FileTypeIcon, FileViewerIcon } from "./fileViewerIcons";
import "./file-viewer.css";

export interface FileViewerModalProps {
  rpc: RpcCaller;
  workspaceId: string;
  sessionId?: string;
  remoteSession?: boolean;
  /** 相対パス指定の解決基準（ワークスペース / Worktree ルート）。 */
  workspaceRoot?: string;
  initialTarget: FileLinkTarget;
  onClose: () => void;
  /** ローカル `.html` / `.htm` を統合ブラウザーで開く。 */
  onOpenHtmlInBrowser?: (target: FileLinkTarget) => void;
  /** 指定時のみヘッダに最小化（`—`）ボタンを表示する。 */
  onMinimize?: () => void;
  /** 指定時のみモーダル左側に開いているビュー一覧サイドバーを表示する。 */
  openViews?: OpenViewsSidebarProps;
}

type LoadState =
  | { status: "loading" }
  | { status: "loaded"; result: FsReadFileResult }
  | { status: "error"; message: string };

const EDITOR_STORAGE_KEY = "nexum.fileViewer.editor";
function VideoPreview({ data, mime }: { data: string; mime: string }) {
  const [url, setUrl] = useState<string>();
  useEffect(() => {
    const src = URL.createObjectURL(mediaBlob(data, mime));
    setUrl(src);
    return () => URL.revokeObjectURL(src);
  }, [data, mime]);
  return <div className="fv-image"><video className="rm-image" controls src={url} /></div>;
}

const RASTER_IMAGE = /\.(?:png|jpe?g|gif|webp|bmp|ico|avif)$/i;
/** `data:` URL で表示してよいラスタ画像 MIME。SVG などスクリプトを含み得る形式は除外する。 */
const RASTER_IMAGE_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/gif",
  "image/webp",
  "image/avif",
  "image/bmp",
  "image/x-icon",
  "image/vnd.microsoft.icon",
]);
const PREVIEWABLE =/\.(?:md|markdown|html?)$/i;
/** ブラウザ・PWA で外部エディタの選択肢として無効表示する既定候補。 */
const FALLBACK_EDITORS: DetectedEditorInfo[] = [
  { kind: "vscode", displayName: "VS Code", available: false },
  { kind: "intellij", displayName: "IntelliJ IDEA", available: false },
];

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function readPreferredEditor(): EditorKind {
  try {
    const stored = localStorage.getItem(EDITOR_STORAGE_KEY);
    if (stored === "vscode" || stored === "intellij" || stored === "cursor" || stored === "zed") return stored;
  } catch {
    // ストレージ不可（プライベートモード等）は既定値で続行する。
  }
  return "vscode";
}

/** 読み込み失敗済みのエントリだけを取り除き、次回選択時に再読込させる。 */
function withoutFailed(map: Map<string, LoadState>, key: string): Map<string, LoadState> {
  if (map.get(key)?.status !== "error") return map;
  const next = new Map(map);
  next.delete(key);
  return next;
}

function isEditableTarget(target: EventTarget | null): boolean {
  return target instanceof HTMLElement && (target.matches("input, textarea, select") || target.isContentEditable);
}

function dirName(path: string): string {
  const index = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  if (index < 0) return path;
  if (index === 0) return "/";
  if (index === 2 && /^[A-Za-z]:/.test(path)) return path.slice(0, index + 1);
  return path.slice(0, index);
}

function isWithinRoot(path: string, root: string): boolean {
  const base = comparable(root);
  const target = comparable(path);
  return target === base || target.startsWith(`${base}/`);
}

/** トークン済みの行は `.nx-tok-*` の `<span>` で着色し、未着色・空行は元の文字列で描画する。 */
function renderLine(line: string, tokens: SyntaxLineTokens | undefined) {
  if (!tokens || tokens.length === 0) return line || " ";
  return tokens.map((token, index) =>
    token.tokenType ? (
      <span key={index} className={`nx-tok nx-tok-${token.tokenType}`}>
        {token.text}
      </span>
    ) : (
      token.text
    ),
  );
}

/**
 * 行番号付きコード表示・Markdown/HTML/画像プレビュー・外部エディタ起動・右側ファイルツリーを持つ
 * インアプリファイルビューア（遅延チャンク）。`document.body` へポータル描画する。
 */
export function FileViewerModal({
  rpc,
  workspaceId,
  sessionId,
  remoteSession,
  workspaceRoot,
  initialTarget,
  onClose,
  onOpenHtmlInBrowser,
  onMinimize,
  openViews,
}: FileViewerModalProps) {
  const { t } = useTranslation();
  const [tabs, setTabs] = useState<FileLinkTarget[]>(() => [
    { ...initialTarget, path: resolveWorkspacePath(initialTarget.path, workspaceRoot) },
  ]);
  const [activeIndex, setActiveIndex] = useState(0);
  const [loads, setLoads] = useState<Map<string, LoadState>>(() => new Map());
  const [maximized, setMaximized] = useState(false);
  const [treeOpen, setTreeOpen] = useState(true);
  const [wrap, setWrap] = useState(true);
  const [preview, setPreview] = useState(false);
  const [editors, setEditors] = useState<DetectedEditorInfo[]>([]);
  const [preferredEditor, setPreferredEditor] = useState<EditorKind>(readPreferredEditor);
  const [editorMenuOpen, setEditorMenuOpen] = useState(false);
  const [revealRequest, setRevealRequest] = useState<RevealRequest | null>(null);
  const [treeRoot, setTreeRoot] = useState<string | null>(null);
  const [menu, setMenu] = useState<{ x: number; y: number; items: ContextMenuItem[] } | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [highlight, setHighlight] = useState<{ lines: string[]; tokens: SyntaxLineTokens[] } | null>(null);
  const codeRef = useRef<HTMLDivElement>(null);
  // `loads` のキーは `comparable` で正規化したパス。読み込み中キーと世代で二重要求・古い応答の上書きを防ぐ。
  const inFlightRef = useRef(new Set<string>());
  const generationRef = useRef(0);
  const mountedRef = useRef(false);
  const scopeKey = `${workspaceId}\n${sessionId ?? ""}`;
  const scopeRef = useRef(scopeKey);

  const active = tabs[activeIndex] ?? tabs[0];
  const activeKey = comparable(active.path);
  const load = loads.get(activeKey);
  const result = load?.status === "loaded" ? load.result : null;
  // ピアのファイルは自端末に無いため、自端末の OS 起動系アクションを使わせない。
  const isPeer = isPeerScopedId(workspaceId);
  const desktop = isDesktopShellAvailable() && !isPeer;
  const localOnlyHint = isPeer ? t("fileViewer.peerLocalOnlyHint") : t("fileViewer.desktopOnlyHint");
  const scope = { workspaceId, ...(sessionId ? { sessionId } : {}) };
  const rpcScope = { workspace_id: workspaceId, ...(sessionId ? { session_id: sessionId } : {}) };

  const report = useCallback((error: unknown, fallbackKey?: string) => {
    setActionError(formatUserErrorMessage(error, fallbackKey));
  }, []);

  useEffect(() => {
    void detectEditors().then(setEditors, () => setEditors([]));
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (scopeRef.current === scopeKey) return;
    scopeRef.current = scopeKey;
    generationRef.current += 1;
    inFlightRef.current.clear();
    setLoads(new Map());
    setTreeRoot(null);
  }, [scopeKey]);

  useEffect(() => {
    const key = activeKey;
    if (loads.has(key) || inFlightRef.current.has(key)) return;
    const generation = generationRef.current;
    const current = () => mountedRef.current && generation === generationRef.current;
    inFlightRef.current.add(key);
    setLoads((prev) => new Map(prev).set(key, { status: "loading" }));
    rpc("fs.read_file", {
      workspace_id: workspaceId,
      ...(sessionId ? { session_id: sessionId } : {}),
      path: active.path,
      include_binary_base64: RASTER_IMAGE.test(active.path),
    })
      .then((next) => {
        if (!current()) return;
        setLoads((prev) => new Map(prev).set(key, { status: "loaded", result: next }));
        setTreeRoot((prev) => (prev && isWithinRoot(next.resolved_path, prev) ? prev : next.root_path));
      })
      .catch((error: unknown) => {
        if (!current()) return;
        const message = formatUserErrorMessage(error);
        setLoads((prev) => new Map(prev).set(key, { status: "error", message }));
      })
      .finally(() => {
        if (generation === generationRef.current) inFlightRef.current.delete(key);
      });
  }, [activeKey, active.path, loads, rpc, workspaceId, sessionId]);

  const lines = useMemo(
    () => (result?.content_kind === "utf8_text" && result.content != null ? result.content.split(/\r\n|\r|\n/) : null),
    [result],
  );

  useEffect(() => {
    if (!result) return;
    setTreeRoot((prev) => (prev && isWithinRoot(result.resolved_path, prev) ? prev : result.root_path));
  }, [result]);

  // 遅延チャンクで行単位トークンを得る。対象行が差し替わった後に届いた古い結果は `lines` の同一性で破棄する。
  const fileName = result?.file_name;
  useEffect(() => {
    if (!lines || preview) return;
    let cancelled = false;
    tokenizeCodeLinesAsync(lines.join("\n"), fileName).then(
      (tokens) => {
        if (!cancelled && tokens.length === lines.length) setHighlight({ lines, tokens });
      },
      () => {},
    );
    return () => {
      cancelled = true;
    };
  }, [lines, fileName, preview]);
  const lineTokens = highlight && highlight.lines === lines ? highlight.tokens : null;

  const startLine = active.startLine;
  const endLine = active.endLine ?? active.startLine;

  useEffect(() => {
    if (!lines || !startLine || preview) return;
    codeRef.current
      ?.querySelector<HTMLElement>(`[data-line="${startLine}"]`)
      ?.scrollIntoView?.({ block: "center" });
  }, [lines, startLine, preview]);

  const availableEditors = desktop ? editors.filter((editor) => editor.available) : [];
  const listedEditors = desktop ? availableEditors : FALLBACK_EDITORS;
  const primaryEditor =
    availableEditors.find((editor) => editor.kind === preferredEditor) ?? availableEditors[0] ?? null;
  const primaryLabel =
    primaryEditor?.displayName ??
    listedEditors.find((editor) => editor.kind === preferredEditor)?.displayName ??
    t("fileViewer.editorVsCode");
  const openExternalCombo = useKeybindStore()["fileViewer.openExternal"];
  const shortcut = openExternalCombo && formatCombo(openExternalCombo);
  const revealLabel =
    desktopPlatform() === "macos"
      ? t("fileViewer.revealMac")
      : desktopPlatform() === "linux"
        ? t("fileViewer.revealLinux")
        : t("fileViewer.revealWindows");
  const targetPath = result?.resolved_path ?? active.path;
  const column = active.column;

  const openWith = useCallback(
    (kind: EditorKind) => {
      setEditorMenuOpen(false);
      setPreferredEditor(kind);
      try {
        localStorage.setItem(EDITOR_STORAGE_KEY, kind);
      } catch {
        // 保存できなくても今回の起動は続行する。
      }
      void openFileWith({
        workspaceId,
        ...(sessionId ? { sessionId } : {}),
        path: targetPath,
        editor: kind,
        ...(startLine ? { line: startLine } : {}),
        ...(column ? { column } : {}),
      }).catch(report);
    },
    [workspaceId, sessionId, targetPath, startLine, column, report],
  );

  const reveal = () => {
    setEditorMenuOpen(false);
    void revealInExplorer({ ...scope, path: targetPath }).catch(report);
  };

  const selectTab = (index: number) => {
    const tab = tabs[index];
    if (!tab) return;
    setPreview(false);
    setLoads((prev) => withoutFailed(prev, comparable(tab.path)));
    setActiveIndex(index);
  };

  const openTab = (target: FileLinkTarget) => {
    setActionError(null);
    setPreview(false);
    setRevealRequest(null);
    const key = comparable(target.path);
    setLoads((prev) => withoutFailed(prev, key));
    const index = tabs.findIndex((tab) => comparable(tab.path) === key);
    setTabs((prev) => {
      const existing = prev.findIndex((tab) => comparable(tab.path) === key);
      return existing >= 0 ? prev.map((tab, i) => (i === existing ? target : tab)) : [...prev, target];
    });
    setActiveIndex(index >= 0 ? index : tabs.length);
  };

  // 親が `key` を変えずに別ファイル・同一ファイルの別行範囲を指定したら、該当タブ・行へ同期する。
  const { path: initialPath, startLine: initialStart, endLine: initialEnd, column: initialColumn } = initialTarget;
  const targetKey = [scopeKey, initialPath, initialStart, initialEnd, initialColumn].join("\n");
  const targetKeyRef = useRef(targetKey);
  useEffect(() => {
    if (targetKeyRef.current === targetKey) return;
    targetKeyRef.current = targetKey;
    openTab({ ...initialTarget, path: resolveWorkspacePath(initialPath, workspaceRoot) });
  }, [targetKey]);

  const revealInTree = (path: string) => {
    setTreeOpen(true);
    setRevealRequest((prev) => ({ path, seq: (prev?.seq ?? 0) + 1 }));
  };

  const closeTab = (index: number) => {
    if (tabs.length === 1) {
      onClose();
      return;
    }
    setTabs((prev) => prev.filter((_, i) => i !== index));
    setActiveIndex((prev) => (prev > index || prev === tabs.length - 1 ? Math.max(0, prev - 1) : prev));
  };

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      // IME 変換中の Escape / Enter 等は変換操作として入力欄へ任せる。
      if (event.isComposing || event.keyCode === 229) return;
      if (event.key === "Escape") {
        if (document.querySelector("[data-media-lightbox-root]")) return;
        // 子のコンテキストメニュー（ツリー・プレビュー内リンク）は自身の Escape 処理で閉じる。
        if (menu || document.querySelector(".nx-context-menu")) return;
        // ファイルビューアから開いた統合ブラウザーは自身の Escape 処理で閉じる。
        if (document.querySelector("[data-integrated-browser-modal-root]")) return;
        event.preventDefault();
        event.stopPropagation();
        if (editorMenuOpen) {
          setEditorMenuOpen(false);
          return;
        }
        onClose();
        return;
      }
      if (matchesKeybind(event, "fileViewer.openExternal")) {
        if (!primaryEditor || isEditableTarget(event.target)) return;
        event.preventDefault();
        openWith(primaryEditor.kind);
      }
    };
    window.addEventListener("keydown", onKeyDown, { capture: true });
    return () => window.removeEventListener("keydown", onKeyDown, { capture: true });
  }, [menu, editorMenuOpen, onClose, primaryEditor, openWith]);

  const download = () => {
    void downloadWorkspaceFile(rpc, { ...rpcScope, path: targetPath }).catch(report);
  };

  const copyAll = async () => {
    if (result?.content == null) return;
    if (await copyToClipboard(result.content)) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    }
  };

  const useTreeRoot = treeRoot !== null && isWithinRoot(targetPath, treeRoot);
  const root = useTreeRoot ? treeRoot : (result?.root_path ?? treeRoot);
  const relative = useTreeRoot
    ? toRelativePath(targetPath, treeRoot)
    : (result?.relative_path ?? toRelativePath(active.path, root ?? workspaceRoot));

  const linkContext = {
    rpc,
    workspaceId,
    workspaceRoot: root ?? workspaceRoot,
    remoteSession,
    sessionId,
    onOpenFile: openTab,
    onOpenHtmlInBrowser,
  };

  const onFileContextMenu = (event: ReactMouseEvent, entry: Pick<FsListDirEntry, "path" | "kind">) => {
    event.preventDefault();
    event.stopPropagation();
    const items = buildFileMenuItems(
      { path: entry.path, directory: entry.kind === "directory" }, linkContext, t, report,
    );
    setMenu({ x: event.clientX, y: event.clientY, items });
  };

  const crumbs = relative.split("/").filter(Boolean);
  const html = isHtmlPath(active.path);
  const previewable = PREVIEWABLE.test(active.path) && lines !== null;

  const renderBody = () => {
    if (!load || load.status === "loading") {
      return <div className="fv-state">{t("fileViewer.loading")}</div>;
    }
    if (load.status === "error") {
      return (
        <div className="fv-state fv-state-error" role="alert">
          {t("fileViewer.loadFailed", { message: load.message })}
        </div>
      );
    }
    const file = load.result;
    const imageMime = file.mime_type?.split(";")[0]?.trim().toLowerCase();
    if (file.data_base64 && !file.truncated && imageMime && VIDEO_MIMES.has(imageMime)) {
      return <VideoPreview data={file.data_base64} mime={imageMime} />;
    }
    if (file.data_base64 && imageMime && RASTER_IMAGE_MIMES.has(imageMime)) {
      return (
        <div className="fv-image">
          <img src={`data:${imageMime};base64,${file.data_base64}`} alt={file.file_name} />
        </div>
      );
    }
    if (!lines) {
      return (
        <div className="fv-binary">
          <FileTypeIcon name={file.file_name} />
          <p>{t("fileViewer.binaryNotice", { size: formatBytes(file.byte_length) })}</p>
          <button type="button" className="fv-text-btn" onClick={download}>
            <Icon name="import" />
            <span>{t("fileViewer.download")}</span>
          </button>
        </div>
      );
    }
    if (preview && previewable) {
      if (html) {
        return (
          <iframe
            className="fv-html-preview"
            title={file.file_name}
            sandbox=""
            referrerPolicy="no-referrer"
            srcDoc={buildSandboxedSrcDoc(file.content ?? "", "html")}
          />
        );
      }
      const baseDir = dirName(file.resolved_path);
      return (
        <div className="fv-markdown">
          <LinkActionContext.Provider
            value={{
              ...linkContext,
              workspaceRoot: baseDir,
              onOpenFile: (target) => openTab({ ...target, path: resolveWorkspacePath(target.path, baseDir) }),
            }}
          >
            <RichMessageView
              text={file.content ?? ""}
              defaultMode="preview"
              previewImage={(imgPath) =>
                rpc("fs.preview_image", { ...rpcScope, path: resolveWorkspacePath(imgPath, baseDir) })
              }
            />
          </LinkActionContext.Provider>
        </div>
      );
    }
    return (
      <div className="fv-code" data-wrap={wrap ? "true" : "false"} ref={codeRef}>
        {lines.map((line, index) => {
          const number = index + 1;
          const highlighted = startLine !== undefined && endLine !== undefined && number >= startLine && number <= endLine;
          return (
            <div key={number} className="fv-line" data-line={number} data-highlighted={highlighted ? "true" : undefined}>
              <span className="fv-gutter" aria-hidden="true">
                {number}
              </span>
              <span className="fv-text">{renderLine(line, lineTokens?.[index])}</span>
            </div>
          );
        })}
      </div>
    );
  };

  return createPortal(
    <div className="fv-backdrop" onClick={onClose}>
      <section
        className="fv-modal"
        role="dialog"
        aria-modal="true"
        aria-label={t("fileViewer.title")}
        data-file-viewer-modal-root="true"
        data-maximized={maximized ? "true" : "false"}
        onClick={(event) => event.stopPropagation()}
      >
        {openViews && <OpenViewsSidebar {...openViews} />}
        <div className="fv-column">
          <header className="fv-header">
            <div className="fv-tabs" role="tablist">
              {tabs.map((tab, index) => (
                <div key={tab.path} className="fv-tab" data-active={index === activeIndex ? "true" : undefined}
                  onContextMenu={(event) => onFileContextMenu(event, { path: tab.path, kind: "file" })}>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={index === activeIndex}
                    className="fv-tab-label"
                    title={tab.path}
                    onClick={() => selectTab(index)}
                  >
                    <FileTypeIcon name={baseName(tab.path)} />
                    <span className="fv-tab-title" data-file-kind={classifyFileKind(tab.path)}>
                      {baseName(tab.path)}
                    </span>
                  </button>
                  <button
                    type="button"
                    className="fv-tab-close"
                    aria-label={t("fileViewer.closeTab")}
                    title={t("fileViewer.closeTab")}
                    onClick={() => closeTab(index)}
                  >
                    <Icon name="x" />
                  </button>
                </div>
              ))}
            </div>
            <div className="fv-header-actions">
              {onMinimize && (
                <button
                  type="button"
                  className="fv-icon-btn"
                  aria-label={t("openViews.minimize")}
                  title={t("openViews.minimize")}
                  onClick={onMinimize}
                >
                  <Icon name="winMinimize" />
                </button>
              )}
              <button
                type="button"
                className="fv-icon-btn"
                aria-label={maximized ? t("fileViewer.restoreSize") : t("fileViewer.maximize")}
                title={maximized ? t("fileViewer.restoreSize") : t("fileViewer.maximize")}
                onClick={() => setMaximized((prev) => !prev)}
              >
                <FileViewerIcon name={maximized ? "restore" : "maximize"} />
              </button>
              <button
                type="button"
                className="fv-icon-btn"
                aria-pressed={treeOpen}
                aria-label={t("fileViewer.toggleTree")}
                title={t("fileViewer.toggleTree")}
                onClick={() => setTreeOpen((prev) => !prev)}
              >
                <Icon name="sidebarRight" />
              </button>
              <button
                type="button"
                className="fv-icon-btn"
                aria-label={t("common.close")}
                title={t("common.close")}
                onClick={onClose}
              >
                <Icon name="x" />
              </button>
            </div>
          </header>

          <div className="fv-toolbar">
            <nav className="fv-breadcrumbs" aria-label={t("fileViewer.title")}>
              {root && (
                <button type="button" className="fv-crumb" onClick={() => revealInTree(root)}>
                  {baseName(root)}
                </button>
              )}
              {crumbs.map((segment, index) => {
                const last = index === crumbs.length - 1;
                return (
                  <span key={`${index}-${segment}`} className="fv-crumb-item">
                    <Icon name="chevronRight" />
                    {last || !root ? (
                      <span
                        className="fv-crumb fv-crumb-current"
                        data-file-kind={last ? classifyFileKind(segment) : undefined}
                      >
                        {segment}
                      </span>
                    ) : (
                      <button
                        type="button"
                        className="fv-crumb"
                        onClick={() => revealInTree(resolveWorkspacePath(crumbs.slice(0, index + 1).join("/"), root))}
                      >
                        {segment}
                      </button>
                    )}
                  </span>
                );
              })}
            </nav>

            <div className="fv-toolbar-actions">
              {html && (
                <>
                  <button
                    type="button"
                    className="fv-icon-btn"
                    disabled={!onOpenHtmlInBrowser}
                    aria-label={t("linkMenu.openInIntegratedBrowser")}
                    title={t("linkMenu.openInIntegratedBrowser")}
                    onClick={() => onOpenHtmlInBrowser?.({ path: targetPath })}
                  >
                    <FileViewerIcon name="globe" />
                  </button>
                  <button
                    type="button"
                    className="fv-icon-btn"
                    disabled={!desktop}
                    aria-label={t("linkMenu.openInDefaultBrowser")}
                    title={desktop ? t("linkMenu.openInDefaultBrowser") : localOnlyHint}
                    onClick={() => void openLocalHtmlInBrowser({ ...scope, path: targetPath }).catch(report)}
                  >
                    <FileViewerIcon name="externalLink" />
                  </button>
                </>
              )}
              {previewable && (
                <div className="fv-segmented" role="group" aria-label={t("fileViewer.viewPreview")}>
                  <button type="button" aria-pressed={!preview} onClick={() => setPreview(false)}>
                    {t("fileViewer.viewCode")}
                  </button>
                  <button type="button" aria-pressed={preview} onClick={() => setPreview(true)}>
                    {t("fileViewer.viewPreview")}
                  </button>
                </div>
              )}

              <div className="fv-split" data-open={editorMenuOpen ? "true" : undefined}>
                <button
                  type="button"
                  className="fv-split-main"
                  disabled={!primaryEditor}
                  title={
                    primaryEditor
                      ? `${t("fileViewer.openWithEditor", { editor: primaryEditor.displayName })}${shortcut ? ` (${shortcut})` : ""}`
                      : localOnlyHint
                  }
                  aria-label={t("fileViewer.openWithEditor", { editor: primaryLabel })}
                  onClick={() => primaryEditor && openWith(primaryEditor.kind)}
                >
                  <EditorIcon kind={primaryEditor?.kind ?? preferredEditor} />
                </button>
                <button
                  type="button"
                  className="fv-split-toggle"
                  aria-haspopup="menu"
                  aria-expanded={editorMenuOpen}
                  aria-label={t("fileViewer.openWith")}
                  title={t("fileViewer.openWith")}
                  onClick={() => setEditorMenuOpen((prev) => !prev)}
                >
                  <Icon name="chevronDown" />
                </button>
                {editorMenuOpen && (
                  <div className="fv-editor-menu" role="menu" aria-label={t("fileViewer.openWith")}>
                    {listedEditors.map((editor) => (
                      <button
                        key={editor.kind}
                        type="button"
                        role="menuitem"
                        className="fv-editor-item"
                        disabled={!editor.available}
                        title={editor.available ? undefined : localOnlyHint}
                        onClick={() => openWith(editor.kind)}
                      >
                        <EditorIcon kind={editor.kind} />
                        <span className="fv-editor-name">{editor.displayName}</span>
                        {editor.kind === (primaryEditor?.kind ?? preferredEditor) && (editor.shortcutHint ?? shortcut) && (
                          <kbd className="fv-editor-shortcut">{editor.shortcutHint ?? shortcut}</kbd>
                        )}
                      </button>
                    ))}
                    <button
                      type="button"
                      role="menuitem"
                      className="fv-editor-item"
                      disabled={!desktop}
                      title={desktop ? undefined : localOnlyHint}
                      onClick={reveal}
                    >
                      <EditorIcon kind="explorer" />
                      <span className="fv-editor-name">{revealLabel}</span>
                    </button>
                  </div>
                )}
              </div>

              <button
                type="button"
                className="fv-icon-btn"
                aria-pressed={wrap}
                aria-label={t("fileViewer.wordWrap")}
                title={t("fileViewer.wordWrap")}
                onClick={() => setWrap((prev) => !prev)}
              >
                <FileViewerIcon name="wrap" />
              </button>
              <button
                type="button"
                className="fv-icon-btn"
                disabled={result?.content == null}
                aria-label={t("fileViewer.copyContent")}
                title={t("fileViewer.copyContent")}
                onClick={() => void copyAll()}
              >
                <Icon name={copied ? "check" : "copy"} />
              </button>
              <button
                type="button"
                className="fv-icon-btn"
                disabled={!result}
                aria-label={t("fileViewer.download")}
                title={t("fileViewer.download")}
                onClick={download}
              >
                <Icon name="import" />
              </button>
            </div>
          </div>

          {result?.truncated && (
            <div className="fv-banner" role="status">
              {t("fileViewer.truncatedNotice", { size: formatBytes(result.byte_length) })}
            </div>
          )}
          {actionError && (
            <div className="fv-banner fv-banner-error" role="alert">
              {actionError}
            </div>
          )}

          <div className="fv-main">
            <div className="fv-content">{renderBody()}</div>
            {treeOpen && root && (
              <FileTreePane
                rpc={rpc}
                workspaceId={workspaceId}
                sessionId={sessionId}
                rootPath={root}
                activePath={targetPath}
                revealRequest={revealRequest}
                onOpenFile={(path) => openTab({ path })}
                onEntryContextMenu={onFileContextMenu}
              />
            )}
          </div>
        </div>
        {menu && <ContextMenu open x={menu.x} y={menu.y} items={menu.items} onClose={() => setMenu(null)} />}
      </section>
    </div>,
    document.body,
  );
}

export default FileViewerModal;
