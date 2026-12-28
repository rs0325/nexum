import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type ClipboardEvent,
  type DragEvent,
} from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import type { PromptAttachmentInput, PromptAttachmentKind } from "@nexum/rpc-types";
import { Icon } from "../components/icons";
import { formatUserErrorMessage } from "../errors/formatUserError";
import {
  isDesktopDialogAvailable,
  isDesktopDialogUnavailableError,
  pickDesktopDirectory,
  type PickPathResult,
} from "../desktop-dialog";
import { MediaLightbox, VideoThumbnail, VIDEO_PATH } from "../rich-message/LocalImagePreview";
import { NativeFileIcon } from "../components/NativeFileIcon";
import { classifyFileKind } from "../file-viewer/fileKind";
import "./composer.css";

export interface ComposerAttachmentItem {
  id: string;
  kind: PromptAttachmentKind;
  displayName: string;
  byteLength?: number;
  mimeType?: string;
  previewUrl?: string;
  stagedId?: string;
  stagedPath?: string;
  hostPath?: string;
  staging?: boolean;
  error?: string;
}

export interface AttachmentBarProps {
  remote?: boolean;
  onOpenFile?: (target: { path: string }) => void;
  onFileContextMenu?: (event: React.MouseEvent, path: string, directory: boolean) => void;
  attachments: ComposerAttachmentItem[];
  onAddFiles: (files: File[]) => void;
  onAddDirectory?: (path: string) => void;
  /** Desktop ダイアログ非対応環境でのフォールバック（Web フォルダブラウザ起動等）。 */
  onPickDirectoryFallback?: () => void;
  /** テスト差し替え用のディレクトリ選択関数（既定は `pickDesktopDirectory`）。 */
  pickDirectory?: () => Promise<PickPathResult>;
  /** ディレクトリ選択でダイアログ非対応以外のエラーが発生したときのコールバック。 */
  onDirectoryError?: (error: unknown) => void;
  /** 1 ファイルあたりの最大許容バイト数（未指定時は制限なし）。 */
  maxFileBytes?: number;
  /** サイズ上限超過ファイルが検出されたときのコールバック。 */
  onFileSizeExceeded?: (rejectedFiles: File[], maxFileBytes: number) => void;
  onRemove: (id: string) => void;
  disabled?: boolean;
  dragActive?: boolean;
}

/** バイト長を人間が読みやすい表記へ整形する。 */
export function formatByteSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/** クリップボードイベント (`Ctrl+V`) から画像ファイル配列を抽出する。 */
export function extractPastedImages(clipboardData: DataTransfer | null | undefined): File[] {
  if (!clipboardData) return [];
  const files: File[] = [];

  if (clipboardData.items && clipboardData.items.length > 0) {
    for (let i = 0; i < clipboardData.items.length; i += 1) {
      const item = clipboardData.items[i];
      if (item.kind === "file" && item.type.startsWith("image/")) {
        const file = item.getAsFile();
        if (file) files.push(file);
      }
    }
  } else if (clipboardData.files && clipboardData.files.length > 0) {
    for (let i = 0; i < clipboardData.files.length; i += 1) {
      const file = clipboardData.files[i];
      if (file.type.startsWith("image/")) {
        files.push(file);
      }
    }
  }

  return files;
}

/** ドロップイベント (`DataTransfer`) からファイル配列を抽出する。 */
export function extractDroppedFiles(dataTransfer: DataTransfer | null | undefined): File[] {
  if (!dataTransfer?.files || dataTransfer.files.length === 0) return [];
  return Array.from(dataTransfer.files);
}

/** HTML5 ドロップ項目を通常ファイルとフォルダに分ける。フォルダ判定できない環境では `files` をそのまま使う。 */
function partitionDroppedItems(dataTransfer: DataTransfer | null | undefined): {
  files: File[];
  hasDirectory: boolean;
} {
  const items = dataTransfer?.items;
  if (!items || items.length === 0) return { files: extractDroppedFiles(dataTransfer), hasDirectory: false };
  const files: File[] = [];
  let hasDirectory = false;
  for (let i = 0; i < items.length; i += 1) {
    const item = items[i];
    if (item.kind !== "file") continue;
    if (item.webkitGetAsEntry?.()?.isDirectory) {
      hasDirectory = true;
      continue;
    }
    const file = item.getAsFile();
    if (file) files.push(file);
  }
  return hasDirectory ? { files, hasDirectory } : { files: extractDroppedFiles(dataTransfer), hasDirectory };
}

function hasDraggedFiles(dataTransfer: DataTransfer | null | undefined): boolean {
  if (!dataTransfer?.types) return false;
  return Array.from(dataTransfer.types).includes("Files");
}

function partitionFilesBySize(
  files: File[],
  maxFileBytes?: number,
): { accepted: File[]; rejected: File[] } {
  if (typeof maxFileBytes !== "number" || !Number.isFinite(maxFileBytes) || maxFileBytes <= 0) {
    return { accepted: files, rejected: [] };
  }
  const accepted: File[] = [];
  const rejected: File[] = [];
  for (const file of files) {
    if (file.size > maxFileBytes) {
      rejected.push(file);
    } else {
      accepted.push(file);
    }
  }
  return { accepted, rejected };
}

/** セッションパネルのドラッグ＆ドロップと `Ctrl+V` 画像貼り付けをまとめて扱うフック。 */
export function useComposerDropAndPaste({
  onAddFiles,
  disabled = false,
  maxFileBytes,
  onFileSizeExceeded,
  onDropError,
}: {
  onAddFiles: (files: File[]) => void;
  disabled?: boolean;
  maxFileBytes?: number;
  onFileSizeExceeded?: (rejectedFiles: File[], maxFileBytes: number) => void;
  /** フォルダの直接ドロップなど、添付できないドロップの案内文言を受け取る。 */
  onDropError?: (message: string) => void;
}) {
  const { t } = useTranslation();
  const [dragActive, setDragActive] = useState(false);
  const dragDepthRef = useRef(0);

  useEffect(() => {
    if (disabled) {
      dragDepthRef.current = 0;
      setDragActive(false);
    }
  }, [disabled]);

  const emitFiles = useCallback(
    (files: File[]) => {
      if (files.length === 0) return;
      const { accepted, rejected } = partitionFilesBySize(files, maxFileBytes);
      if (rejected.length > 0 && typeof maxFileBytes === "number") {
        onFileSizeExceeded?.(rejected, maxFileBytes);
      }
      if (accepted.length > 0) {
        onAddFiles(accepted);
      }
    },
    [maxFileBytes, onAddFiles, onFileSizeExceeded],
  );

  const onDragEnter = useCallback(
    (event: DragEvent) => {
      if (disabled || !hasDraggedFiles(event.dataTransfer)) return;
      event.preventDefault();
      dragDepthRef.current += 1;
      setDragActive(true);
    },
    [disabled],
  );

  const onDragOver = useCallback(
    (event: DragEvent) => {
      if (disabled || !hasDraggedFiles(event.dataTransfer)) return;
      event.preventDefault();
    },
    [disabled],
  );

  const onDragLeave = useCallback(
    (event: DragEvent) => {
      if (disabled || !hasDraggedFiles(event.dataTransfer)) return;
      event.preventDefault();
      dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
      if (dragDepthRef.current === 0) {
        setDragActive(false);
      }
    },
    [disabled],
  );

  const onDrop = useCallback(
    (event: DragEvent) => {
      if (disabled) return;
      dragDepthRef.current = 0;
      setDragActive(false);
      const { files, hasDirectory } = partitionDroppedItems(event.dataTransfer);
      if (files.length > 0 || hasDirectory || hasDraggedFiles(event.dataTransfer)) {
        event.preventDefault();
      }
      if (hasDirectory) {
        onDropError?.(t("composer.dropFolderBrowserUnsupported"));
      }
      if (files.length > 0) {
        emitFiles(files);
      }
    },
    [disabled, emitFiles, onDropError, t],
  );

  const onPaste = useCallback(
    (event: ClipboardEvent) => {
      if (disabled) return;
      const images = extractPastedImages(event.clipboardData);
      if (images.length > 0) {
        event.preventDefault();
        emitFiles(images);
      }
    },
    [disabled, emitFiles],
  );

  return {
    dragActive,
    dropHandlers: {
      onDragEnter,
      onDragOver,
      onDragLeave,
      onDrop,
    },
    onPaste,
  };
}

export type HostPathAttachmentInput = Extract<PromptAttachmentInput, { source: "host_path" }> & { byteLength?: number };

function normalizeHostPath(path: string): string {
  const slashed = path.replace(/\\/g, "/").replace(/\/+/g, "/");
  const trimmed = slashed.length > 1 ? slashed.replace(/\/+$/, "") : slashed;
  return /^[a-zA-Z]:(\/|$)/.test(trimmed) ? trimmed[0].toLowerCase() + trimmed.slice(1) : trimmed;
}

/**
 * `targetPath` がいずれかの許可ルートと同一またはその配下かを判定する。
 * 区切り文字を `/` へ揃え、Windows ドライブレターの大小文字を区別せず、区切り境界で比較する（`/repo` は `/repo-evil` を含まない）。
 */
export function isPathWithinAllowedRoots(targetPath: string, allowedRoots: readonly string[]): boolean {
  const target = normalizeHostPath(targetPath);
  return allowedRoots.some((root) => {
    const base = normalizeHostPath(root);
    if (base === "") return false;
    return target === base || target.startsWith(base.endsWith("/") ? base : `${base}/`);
  });
}

const IMAGE_EXTENSION = /\.(png|jpe?g|gif|webp|bmp|svg)$/i;
const TEXT_EXTENSION =
  /\.(txt|md|markdown|json|jsonc|ya?ml|toml|csv|tsv|log|xml|html?|css|scss|[cm]?[jt]sx?|rs|py|go|java|kt|swift|rb|php|cs|c|h|cc|cpp|hpp|sh|ps1|sql|ini|cfg|conf)$/i;

function hostPathKind(entry: DesktopDroppedEntry): PromptAttachmentKind {
  if (entry.isDirectory) return "directory";
  if (IMAGE_EXTENSION.test(entry.name)) return "image";
  return TEXT_EXTENSION.test(entry.name) ? "text_file" : "binary_file";
}

function decodeDroppedFile(content: DesktopDroppedFileContent): File {
  const binary = atob(content.dataBase64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return new File([bytes], content.fileName, content.mimeType ? { type: content.mimeType } : undefined);
}

/** 座標位置のパネルを優先し、該当なしでコンポーザが 1 つだけならそのセッションとする。 */
function resolveDropSessionId(x?: number, y?: number): string | null {
  if (typeof x === "number" && typeof y === "number") {
    const hit = document.elementFromPoint?.(x, y)?.closest("[data-composer-session-id], [data-session-id]");
    if (hit) return hit.getAttribute("data-composer-session-id") ?? hit.getAttribute("data-session-id");
  }
  const all = document.querySelectorAll("[data-composer-session-id]");
  return all.length === 1 ? all[0].getAttribute("data-composer-session-id") : null;
}

export interface DesktopComposerFileDropOptions {
  /** 対象コンポーザのセッション ID（コンポーザ要素の `data-composer-session-id` と一致させる）。 */
  sessionId: string;
  /** ゼロコピー参照を許可するルート（登録済みワークスペースルート・管理 worktree）。 */
  allowedRoots: readonly string[];
  /** 許可ルート配下のファイル・フォルダを `host_path` 添付として受け取る。 */
  onAddHostPaths: (inputs: HostPathAttachmentInput[]) => void;
  /** 許可ルート外のファイルを読み取った内容を `File` として受け取る（既存のステージング経路へ渡す）。 */
  onAddFiles: (files: File[]) => void;
  /** 添付できない項目の案内・読み取り失敗の文言を受け取る。 */
  onError: (message: string) => void;
  disabled?: boolean;
  maxFileBytes?: number;
  onFileSizeExceeded?: (rejectedFiles: File[], maxFileBytes: number) => void;
}

/**
 * デスクトップシェルのネイティブ D&D（`window.__NEXUM_FILE_DROP__`）を購読し、座標が自セッションの
 * パネル上にあるときだけハイライト・添付を行う。ブラウザ版ではブリッジが無いため何もしない。
 */
export function useDesktopComposerFileDrop(options: DesktopComposerFileDropOptions): { desktopDragActive: boolean } {
  const { t } = useTranslation();
  const [desktopDragActive, setDesktopDragActive] = useState(false);
  const latest = useRef({ options, t });
  latest.current = { options, t };
  const generation = useRef(0);

  useEffect(() => {
    generation.current += 1;
    setDesktopDragActive(false);
  }, [options.sessionId, options.disabled]);

  useEffect(() => {
    const bridge = window.__NEXUM_FILE_DROP__;
    if (!bridge) return;

    const handleDrop = (items: DesktopDroppedEntry[]) => {
      const { options: current, t: translate } = latest.current;
      const hostPaths: HostPathAttachmentInput[] = [];
      for (const entry of items) {
        if (isPathWithinAllowedRoots(entry.path, current.allowedRoots)) {
          hostPaths.push({ source: "host_path", path: entry.path, kind: hostPathKind(entry), byteLength: entry.byteLength });
        } else if (entry.isDirectory) {
          current.onError(`${translate("composer.dropFolderOutsideRoot")} (${entry.name})`);
        } else {
          const token = generation.current;
          const fail = (err: unknown) =>
            latest.current.options.onError(
              translate("agent.attachmentFailed", { name: entry.name, message: formatUserErrorMessage(err) }),
            );
          const shell = window.__NEXUM_DESKTOP_SHELL__;
          if (!shell) {
            fail(null);
            continue;
          }
          shell.readDroppedFile(entry.path).then(
            (content) => {
              if (token !== generation.current) return;
              const { maxFileBytes, onFileSizeExceeded, onAddFiles } = latest.current.options;
              const { accepted, rejected } = partitionFilesBySize([decodeDroppedFile(content)], maxFileBytes);
              if (rejected.length > 0 && typeof maxFileBytes === "number") onFileSizeExceeded?.(rejected, maxFileBytes);
              if (accepted.length > 0) onAddFiles(accepted);
            },
            (err: unknown) => {
              if (token !== generation.current) return;
              fail(err);
            },
          );
        }
      }
      if (hostPaths.length > 0) current.onAddHostPaths(hostPaths);
    };

    const unsubscribe = bridge.onDropEvent((payload) => {
      const { options: current } = latest.current;
      if (payload.phase === "leave") {
        setDesktopDragActive(false);
        return;
      }
      const own = !current.disabled && resolveDropSessionId(payload.x, payload.y) === current.sessionId;
      if (payload.phase === "drop") {
        setDesktopDragActive(false);
        if (own && payload.items) handleDrop(payload.items);
        return;
      }
      setDesktopDragActive(own);
    });
    return () => {
      generation.current += 1;
      unsubscribe();
    };
  }, []);

  return { desktopDragActive };
}

export function AttachmentFileTile({ name, path, directory, remote, byteLength, onOpen, onContextMenu }: {
  name: string;
  path: string;
  directory: boolean;
  remote?: boolean;
  byteLength?: number;
  onOpen?: () => void;
  onContextMenu?: React.MouseEventHandler<HTMLElement>;
}) {
  const Preview = onOpen ? "button" : "span";
  return (
    <Preview className="nx-attachment-preview nx-attachment-file" type={onOpen ? "button" : undefined}
      aria-label={name} title={path} onClick={onOpen} onContextMenu={onContextMenu}>
      <NativeFileIcon path={path} directory={directory} remote={remote} size={32} />
      <span className="nx-attachment-name" data-file-kind={classifyFileKind(name, { isDir: directory })}>
        {name}
      </span>
      {byteLength !== undefined && <span className="nx-attachment-size mono">{formatByteSize(byteLength)}</span>}
    </Preview>
  );
}

/** ファイル添付・フォルダ参照・添付タイル一覧を提供するコンポーザバー。 */
export function AttachmentBar({
  attachments,
  remote,
  onOpenFile,
  onFileContextMenu,
  onAddFiles,
  onAddDirectory,
  onPickDirectoryFallback,
  pickDirectory,
  onDirectoryError,
  maxFileBytes,
  onFileSizeExceeded,
  onRemove,
  disabled = false,
  dragActive = false,
}: AttachmentBarProps) {
  const { t } = useTranslation();
  const [previewId, setPreviewId] = useState<string | null>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);

  const handleFileChange = (event: ChangeEvent<HTMLInputElement>) => {
    const files = event.target.files ? Array.from(event.target.files) : [];
    if (files.length > 0) {
      const { accepted, rejected } = partitionFilesBySize(files, maxFileBytes);
      if (rejected.length > 0 && typeof maxFileBytes === "number") {
        onFileSizeExceeded?.(rejected, maxFileBytes);
      }
      if (accepted.length > 0) {
        onAddFiles(accepted);
      }
    }
    event.target.value = "";
  };

  const handlePickDirectory = async () => {
    if (disabled) return;

    const picker = pickDirectory ?? (isDesktopDialogAvailable() ? pickDesktopDirectory : null);
    if (!picker) {
      onPickDirectoryFallback?.();
      return;
    }

    try {
      const result = await picker();
      if (!result.canceled && result.path) {
        onAddDirectory?.(result.path);
      }
    } catch (error) {
      if (isDesktopDialogUnavailableError(error)) {
        onPickDirectoryFallback?.();
      } else {
        onDirectoryError?.(error);
      }
    }
  };

  return (
    <div
      className={dragActive ? "nx-attachment-bar is-drag-active" : "nx-attachment-bar"}
      data-attachment-bar="true"
      data-drag-active={dragActive ? "true" : "false"}
    >
      <div className="nx-attachment-controls">
        <input
          ref={fileInputRef}
          type="file"
          multiple
          hidden
          disabled={disabled}
          onChange={handleFileChange}
          aria-label={t("composer.attachFile")}
        />
        <button
          type="button"
          className="nx-composer-icon-btn"
          disabled={disabled}
          onClick={() => fileInputRef.current?.click()}
          title={t("composer.attachFile")}
          aria-label={t("composer.attachFile")}
        >
          <Icon name="paperclip" />
          <span>{t("composer.attachFile")}</span>
        </button>

        {(onAddDirectory || onPickDirectoryFallback) && (
          <button
            type="button"
            className="nx-composer-icon-btn"
            disabled={disabled}
            onClick={() => void handlePickDirectory()}
            title={t("composer.attachFolder")}
            aria-label={t("composer.attachFolder")}
          >
            <Icon name="folder" />
            <span>{t("composer.attachFolder")}</span>
          </button>
        )}
      </div>

      {attachments.length > 0 && (
        <ul className="nx-attachment-chips" aria-label="添付ファイル一覧">
          {attachments.map((item) => {
            const path = item.stagedPath || item.hostPath;
            const open = path && onOpenFile ? () => onOpenFile({ path }) : undefined;
            const video = Boolean(item.mimeType?.startsWith("video/") || VIDEO_PATH.test(item.displayName));
            const media = item.kind !== "directory" && (item.kind === "image" || video);
            return (
              <li
                key={item.id}
                className="nx-attachment-chip"
                onContextMenu={(event) => {
                  if (path && event.currentTarget.contains(event.target as Node)) {
                    onFileContextMenu?.(event, path, item.kind === "directory");
                  }
                }}
                data-attachment-kind={item.kind}
                data-error={item.error ? "true" : undefined}
              >
                {media && item.previewUrl ? (
                  <button type="button" className="nx-attachment-preview" aria-label={item.displayName}
                    title={path || item.displayName} onClick={(event) => {
                      trigger.current = event.currentTarget;
                      setPreviewId(item.id);
                    }}>
                    {video ? <VideoThumbnail url={item.previewUrl} /> : (
                      <img className="nx-attachment-thumb" src={item.previewUrl} alt={item.displayName} />
                    )}
                  </button>
                ) : (
                  <AttachmentFileTile
                    name={item.displayName}
                    path={item.hostPath || item.stagedPath || item.displayName}
                    directory={item.kind === "directory"}
                    remote={remote}
                    byteLength={item.byteLength}
                    onOpen={open}
                  />
                )}
                {previewId === item.id && item.previewUrl && createPortal(
                  <MediaLightbox url={item.previewUrl} path={path} label={item.displayName}
                    video={video} external={false} onOpenInFileViewer={open} onClose={() => {
                      setPreviewId(null);
                      trigger.current?.focus({ preventScroll: true });
                    }} />,
                  document.body,
                )}
                {item.staging && <span className="nx-attachment-status">…</span>}
                {item.error && (
                  <span className="nx-attachment-error" title={formatUserErrorMessage(item.error)}>
                    !
                  </span>
                )}
                <button
                  type="button"
                  className="nx-attachment-remove"
                  disabled={disabled}
                  onClick={() => onRemove(item.id)}
                  aria-label={`${item.displayName} を削除`}
                >
                  <Icon name="x" />
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
