import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type ClipboardEvent,
  type DragEvent,
} from "react";
import { useTranslation } from "react-i18next";
import type { PromptAttachmentKind } from "@nexum/rpc-types";
import { Icon } from "../components/icons";
import {
  isDesktopDialogAvailable,
  isDesktopDialogUnavailableError,
  pickDesktopDirectory,
  type PickPathResult,
} from "../desktop-dialog";
import "./composer.css";

export interface ComposerAttachmentItem {
  id: string;
  kind: PromptAttachmentKind;
  displayName: string;
  byteLength?: number;
  mimeType?: string;
  previewUrl?: string;
  stagedId?: string;
  hostPath?: string;
  staging?: boolean;
  error?: string;
}

export interface AttachmentBarProps {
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

/** コンポーザ領域のドラッグ＆ドロップと `Ctrl+V` 画像貼り付けをまとめて扱うフック。 */
export function useComposerDropAndPaste({
  onAddFiles,
  disabled = false,
  maxFileBytes,
  onFileSizeExceeded,
}: {
  onAddFiles: (files: File[]) => void;
  disabled?: boolean;
  maxFileBytes?: number;
  onFileSizeExceeded?: (rejectedFiles: File[], maxFileBytes: number) => void;
}) {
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
      const files = extractDroppedFiles(event.dataTransfer);
      if (files.length > 0 || hasDraggedFiles(event.dataTransfer)) {
        event.preventDefault();
      }
      if (files.length > 0) {
        emitFiles(files);
      }
    },
    [disabled, emitFiles],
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

/** ファイル添付・フォルダ参照・添付チップ一覧を提供するコンポーザバー。 */
export function AttachmentBar({
  attachments,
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
          {attachments.map((item) => (
            <li
              key={item.id}
              className="nx-attachment-chip"
              data-attachment-kind={item.kind}
              data-error={item.error ? "true" : undefined}
            >
              {item.kind === "image" && item.previewUrl ? (
                <img
                  className="nx-attachment-thumb"
                  src={item.previewUrl}
                  alt={item.displayName}
                />
              ) : (
                <Icon
                  name={
                    item.kind === "directory"
                      ? "folder"
                      : item.kind === "image"
                        ? "image"
                        : "file"
                  }
                />
              )}
              <span className="nx-attachment-name" title={item.hostPath ?? item.displayName}>
                {item.displayName}
              </span>
              {typeof item.byteLength === "number" && (
                <span className="nx-attachment-size mono">{formatByteSize(item.byteLength)}</span>
              )}
              {item.staging && <span className="nx-attachment-status">…</span>}
              {item.error && (
                <span className="nx-attachment-error" title={item.error}>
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
          ))}
        </ul>
      )}
    </div>
  );
}
