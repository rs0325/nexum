import { useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import type { FsPreviewImageResult } from "@nexum/rpc-types";
import { Icon } from "../components/icons";
import { useNearViewport } from "../syntax/syntaxHighlighter";
import { classifyImageSource, copyToClipboard } from "./clipboardFormatters";

export interface LocalImagePreviewProps {
  src: string;
  alt?: string;
  onOpenInFileViewer?: () => void;
  onContextMenu?: (event: MouseEvent<HTMLElement>) => void;
  previewImage?: (path: string) => Promise<FsPreviewImageResult>;
}

export const VIDEO_PATH = /\.(?:mp4|m4v|mov|webm|ogv|ogg)(?:[?#].*)?$/i;
export const VIDEO_MIMES = new Set(["video/mp4", "video/webm", "video/quicktime", "video/ogg"]);

const ALLOWED_MEDIA_MIMES = new Set([
  ...VIDEO_MIMES,
  "image/png",
  "image/jpeg",
  "image/gif",
  "image/webp",
  "image/avif",
  "image/bmp",
]);

function normalizeMediaMime(mimeType: string): string | null {
  const normalized = mimeType.split(";")[0].trim().toLowerCase();
  return ALLOWED_MEDIA_MIMES.has(normalized) ? normalized : null;
}

export function mediaBlob(base64: string, type: string): Blob {
  const binary = atob(base64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  return new Blob([bytes], { type });
}

/**
 * Markdown 画像プレビュー。
 * - ローカルパス / `file:///` は `previewImage` RPC 経由で Base64 取得 → Blob ObjectURL 表示（アンマウント時必ず revokeObjectURL）
 * - 外部 `https://` / `http://` 画像は `referrerPolicy="no-referrer"` で安全表示
 * - `javascript:` / `data:` 等の危険スキームは遮断
 */
export function LocalImagePreview(props: LocalImagePreviewProps) {
  return <MediaPreview key={props.src} {...props} />;
}

function fileNameFromPath(path: string) {
  return path.split(/[\\/]/).pop() || path;
}

function MediaPreview({ src, alt, previewImage, onOpenInFileViewer, onContextMenu }: LocalImagePreviewProps) {
  const { t, i18n } = useTranslation();
  const [lightboxOpen, setLightboxOpen] = useState(false);
  const triggerRef = useRef<HTMLSpanElement>(null);
  const [observe, ready] = useNearViewport();
  const classified = useMemo(() => classifyImageSource(src), [src]);
  const [objectUrl, setObjectUrl] = useState<string | null>(null);
  const [video, setVideo] = useState(false);
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState(false);
  const [copiedPath, setCopiedPath] = useState(false);

  useEffect(() => {
    if (!ready || classified.kind !== "local" || !previewImage) {
      setObjectUrl(null);
      setLoading(false);
      setFailed(false);
      return;
    }

    let cancelled = false;
    let createdUrl: string | null = null;
    setObjectUrl(null);
    setLoading(true);
    setFailed(false);

    void previewImage(classified.path)
      .then((result) => {
        if (cancelled) return;
        const safeMime = normalizeMediaMime(result.mime_type);
        if (!safeMime) {
          setObjectUrl(null);
          setLoading(false);
          setFailed(true);
          return;
        }
        setVideo(VIDEO_MIMES.has(safeMime));
        const blob = mediaBlob(result.data_base64, safeMime);
        createdUrl = URL.createObjectURL(blob);
        setObjectUrl(createdUrl);
        setLoading(false);
      })
      .catch(() => {
        if (cancelled) return;
        setObjectUrl(null);
        setLoading(false);
        setFailed(true);
      });

    return () => {
      cancelled = true;
      if (createdUrl) {
        URL.revokeObjectURL(createdUrl);
      }
    };
  }, [classified, previewImage, ready]);

  if (classified.kind === "blocked") {
    return (
      <span className="rm-blocked-image" data-blocked-image="true">
        {alt || "[blocked image]"}
      </span>
    );
  }

  const external = classified.kind === "external";
  const path = external ? classified.src : classified.path;
  if (external && VIDEO_PATH.test(new URL(path).pathname)) {
    return <a className="rm-link" href={path} rel="noreferrer">{alt || path}</a>;
  }

  const url = external ? path : objectUrl;
  if (url) {
    const label = alt?.trim() || fileNameFromPath(path);
    const action = i18n.resolvedLanguage === "ja"
      ? (video ? "動画を再生" : "画像を拡大")
      : (video ? "Play video" : "Enlarge image");
    const open = (event: React.SyntheticEvent) => {
      event.preventDefault();
      event.stopPropagation();
      setLightboxOpen(true);
    };
    return (
      <span className="rm-local-image-figure" data-local-image={external ? undefined : "loaded"}>
        <span
          ref={triggerRef}
          role="button"
          tabIndex={0}
          className={video ? "rm-media-thumb is-video" : "rm-media-thumb is-image"}
          aria-label={action + ": " + label}
          onClick={open}
          onContextMenu={onContextMenu}
          onKeyDown={(event) => {
            if (event.key === "Enter" || event.key === " ") open(event);
          }}
        >
          {video ? (
            <>
              <video
                className="rm-image rm-media-thumb-video"
                src={url}
                muted playsInline preload="metadata" tabIndex={-1}
                onLoadedMetadata={({ currentTarget: media }) => {
                  if (media.currentTime === 0) {
                    // WebKit で先頭フレームを表示する。シーク不可の場合はそのままにする。
                    try { media.currentTime = 0.001; } catch {}
                  }
                }}
              />
              <span className="rm-media-play-overlay">
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <polygon points="8,5 19,12 8,19" fill="currentColor" />
                </svg>
              </span>
            </>
          ) : (
            <img className="rm-image rm-media-thumb-img" src={url} alt={alt ?? label}
              loading={external ? "lazy" : undefined} referrerPolicy={external ? "no-referrer" : undefined} />
          )}
        </span>
        {!external && <span className="rm-local-image-caption mono" title={path} onContextMenu={onContextMenu}>{label}</span>}
        {lightboxOpen && createPortal(
          <MediaLightbox
            url={url} path={path} label={label} video={video} external={external}
            onOpenInFileViewer={onOpenInFileViewer}
            onClose={() => {
              setLightboxOpen(false);
              if (triggerRef.current?.isConnected) triggerRef.current.focus({ preventScroll: true });
            }}
          />,
          document.body,
        )}
      </span>
    );
  }

  const handleCopyPath = async (event: React.SyntheticEvent) => {
    event.preventDefault();
    event.stopPropagation();
    const ok = await copyToClipboard(path);
    if (ok) {
      setCopiedPath(true);
      window.setTimeout(() => setCopiedPath(false), 1500);
    }
  };

  return (
    <span ref={observe} className="rm-local-image-card" onContextMenu={onContextMenu}
      data-local-image={loading ? "loading" : failed ? "error" : "fallback"}>
      <Icon name="image" />
      <span className="rm-local-image-label">{alt || path}</span>
      <span className="rm-local-image-path mono">{path}</span>
      <span
        role="button"
        tabIndex={0}
        aria-label={t("linkMenu.copyFullPath")}
        className="rm-action-btn"
        onClick={handleCopyPath}
        onKeyDown={(event) => {
          if (event.key === "Enter" || event.key === " ") void handleCopyPath(event);
        }}
        title={path}
      >
        <Icon name={copiedPath ? "check" : "copy"} />
      </span>
    </span>
  );
}

function MediaLightbox({ url, path, label, video, external, onClose, onOpenInFileViewer }: {
  url: string;
  path: string;
  label: string;
  video: boolean;
  external: boolean;
  onClose: () => void;
  onOpenInFileViewer?: () => void;
}) {
  const { t } = useTranslation();
  const [copied, setCopied] = useState(false);
  const dialog = useRef<HTMLDivElement>(null);
  const videoRef = useRef<HTMLVideoElement>(null);

  useEffect(() => {
    const media = videoRef.current;
    const overflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    return () => {
      media?.pause();
      document.body.style.overflow = overflow;
    };
  }, []);

  useEffect(() => {
    const handleKey = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229) return;
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        event.stopImmediatePropagation();
        onClose();
      } else if (event.key === "Tab" && dialog.current) {
        const items = dialog.current.querySelectorAll<HTMLElement>("button, video[controls]");
        const first = items[0];
        const last = items[items.length - 1];
        if (!dialog.current.contains(document.activeElement) || document.activeElement === (event.shiftKey ? first : last)) {
          event.preventDefault();
          (event.shiftKey ? last : first).focus();
        }
      }
    };
    window.addEventListener("keydown", handleKey, true);
    return () => window.removeEventListener("keydown", handleKey, true);
  }, [onClose]);

  return (
    <div className="rm-lightbox-backdrop" data-media-lightbox-root="true" onClick={(event) => {
      event.stopPropagation();
      onClose();
    }}>
      <div ref={dialog} className="rm-lightbox-dialog" role="dialog" aria-modal="true" aria-label={label}>
        <div className="rm-lightbox-header" onClick={(event) => event.stopPropagation()}>
          <div className="rm-lightbox-info">
            <strong>{label}</strong>
            <span className="rm-lightbox-path mono" title={path}>{path}</span>
          </div>
          <button type="button" aria-label={t(external ? "linkMenu.copyLink" : "linkMenu.copyFullPath")}
            onClick={async () => setCopied(await copyToClipboard(path))}>
            <Icon name={copied ? "check" : "copy"} />
          </button>
          {onOpenInFileViewer && (
            <button type="button" aria-label={t("fileViewer.title")} onClick={() => {
              onClose();
              onOpenInFileViewer();
            }}>
              <Icon name="externalLink" />
            </button>
          )}
          <button type="button" autoFocus aria-label={t("common.close")} onClick={onClose}>
            <Icon name="x" />
          </button>
        </div>
        <div className="rm-lightbox-stage">
          {video ? (
            <video ref={videoRef} className="rm-lightbox-media" src={url} controls autoPlay playsInline
              aria-label={label} onClick={(event) => event.stopPropagation()} />
          ) : (
            <img className="rm-lightbox-media" src={url} alt={label} onClick={(event) => event.stopPropagation()}
              loading={external ? "lazy" : undefined} referrerPolicy={external ? "no-referrer" : undefined} />
          )}
        </div>
      </div>
    </div>
  );
}
