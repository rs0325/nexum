import { useEffect, useMemo, useState } from "react";
import type { FsPreviewImageResult } from "@nexum/rpc-types";
import { Icon } from "../components/icons";
import { useNearViewport } from "../syntax/syntaxHighlighter";
import { classifyImageSource, copyToClipboard } from "./clipboardFormatters";

export interface LocalImagePreviewProps {
  src: string;
  alt?: string;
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

function MediaPreview({ src, alt, previewImage }: LocalImagePreviewProps) {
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

  if (classified.kind === "external") {
    if (VIDEO_PATH.test(new URL(classified.src).pathname)) {
      return <a className="rm-link" href={classified.src} rel="noreferrer">{alt || classified.src}</a>;
    }
    return (
      <img
        className="rm-image"
        src={classified.src}
        alt={alt ?? ""}
        loading="lazy"
        referrerPolicy="no-referrer"
      />
    );
  }

  if (objectUrl) {
    return (
      <span className="rm-local-image-figure" data-local-image="loaded">
        {video ? (
          <video className="rm-image" src={objectUrl} controls preload="metadata" aria-label={alt || classified.path} />
        ) : (
          <img className="rm-image" src={objectUrl} alt={alt ?? classified.path} />
        )}
        <span className="rm-local-image-caption mono">{classified.path}</span>
      </span>
    );
  }

  const handleCopyPath = async () => {
    const ok = await copyToClipboard(classified.path);
    if (ok) {
      setCopiedPath(true);
      window.setTimeout(() => setCopiedPath(false), 1500);
    }
  };

  return (
    <span ref={observe} className="rm-local-image-card" data-local-image={loading ? "loading" : failed ? "error" : "fallback"}>
      <Icon name="image" />
      <span className="rm-local-image-label">{alt || classified.path}</span>
      <span className="rm-local-image-path mono">{classified.path}</span>
      <button
        type="button"
        className="rm-action-btn"
        onClick={() => void handleCopyPath()}
        title={classified.path}
      >
        <Icon name={copiedPath ? "check" : "copy"} />
      </button>
    </span>
  );
}
