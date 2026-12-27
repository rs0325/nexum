import type { FsReadFileParams, FsReadFileResult } from "@nexum/rpc-types";
import type { RpcCaller } from "./daemon-client";

export type DesktopPlatform = NexumDesktopShellBridge["platform"];

/** ダウンロード用に `fs.read_file` へ要求する上限（サーバ側で最大 16 MiB にクランプされる）。 */
const DOWNLOAD_MAX_BYTES = 16 * 1024 * 1024;

const UNAVAILABLE_MESSAGE = "desktop shell bridge unavailable";

function bridge(): NexumDesktopShellBridge | null {
  return typeof window === "undefined" ? null : (window.__NEXUM_DESKTOP_SHELL__ ?? null);
}

function requireBridge(): NexumDesktopShellBridge {
  const value = bridge();
  if (!value) throw new Error(UNAVAILABLE_MESSAGE);
  return value;
}

/** 外部エディタ起動・エクスプローラー表示などのデスクトップ専用操作が使えるか。ブラウザ・PWA では `false`。 */
export function isDesktopShellAvailable(): boolean {
  return bridge() !== null;
}

/** 実体を参照しない場合はファイル名だけを渡す。 */
export async function getFileIcon(pathOrName: string, isDirectory = false) {
  return bridge()?.getFileIcon?.(pathOrName, isDirectory) ?? null;
}

/** デスクトップシェルのホスト OS。ブラウザ・PWA では `null`。 */
export function desktopPlatform(): DesktopPlatform | null {
  return bridge()?.platform ?? null;
}

/**
 * 外部 URL を検証し、正規化済み `href` を返す。
 * `http://` / `https://` で始まり、ホスト名あり・認証情報なし・制御文字や前後空白なしの場合だけ許可し、それ以外は `null`。
 * `http:example.com` のように URL パーサーの補完に頼る表記も拒否する。
 */
export function validateExternalUrl(raw: string): string | null {
  if (/[\u0000-\u001F\u007F-\u009F]/.test(raw) || raw !== raw.trim()) return null;
  if (!/^https?:\/\/[^/\\]/i.test(raw)) return null;
  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
  if (!parsed.hostname || parsed.username || parsed.password) return null;
  return parsed.href;
}

/** メニュー表示用。起動時はホスト側で実体の拡張子を再検証する。 */
export function isExecutablePath(path: string, platform = desktopPlatform(), directory?: boolean): boolean {
  const extensions = {
    windows: ["exe", "bat", "cmd", "ps1"],
    macos: ["sh", "bash", "zsh", "command", "app"],
    linux: ["sh", "bash", "zsh", "appimage"],
  };
  const ext = /[^/\\]\.([a-z0-9]+)$/i.exec(path)?.[1];
  if (directory !== undefined && directory !== (ext?.toLowerCase() === "app")) return false;
  return Boolean(platform && ext && extensions[platform].includes(ext.toLowerCase()));
}

/** メニュー表示用。ホスト側ではリンク解決後の実体を再検証する。 */
export function isImageViewerPath(path: string, directory = false): boolean {
  return !directory && /[^/\\]\.(?:png|jpe?g|gif|webp|bmp|ico|avif|tiff?|heic|heif)$/i.test(path);
}

export async function openImageInViewer(scope: DesktopFileScope): Promise<void> {
  return requireBridge().openImageInViewer(scope);
}

/** ホスト側で実体パスと作業フォルダを確認し、承認時に起動する。 */
export async function executeFile(scope: DesktopFileScope): Promise<void> {
  return requireBridge().executeFile(scope);
}

export async function copyFileToClipboard(scope: DesktopFileScope): Promise<void> {
  return requireBridge().copyFileToClipboard(scope);
}

/** ホスト上の外部エディタを検出する。ブラウザ・PWA では空配列。 */
export async function detectEditors(): Promise<DetectedEditorInfo[]> {
  const value = bridge();
  return value ? value.detectEditors() : [];
}

/** 許可リストの外部エディタでファイルを開く。ブリッジが無い環境では reject する。 */
export async function openFileWith(opts: Parameters<NexumDesktopShellBridge["openFileWith"]>[0]): Promise<void> {
  return requireBridge().openFileWith(opts);
}

/** OS のファイルマネージャーで対象を選択表示する。ブリッジが無い環境では reject する。 */
export async function revealInExplorer(opts: Parameters<NexumDesktopShellBridge["revealInExplorer"]>[0]): Promise<void> {
  return requireBridge().revealInExplorer(opts);
}

/** ローカル `.html` / `.htm` を OS 既定ブラウザーで開く。ブリッジが無い環境では reject する。 */
export async function openLocalHtmlInBrowser(
  opts: Parameters<NexumDesktopShellBridge["openLocalHtmlInBrowser"]>[0],
): Promise<void> {
  return requireBridge().openLocalHtmlInBrowser(opts);
}

/** ネイティブ D&D で受け取ったファイルを読み取る。ブリッジが無い環境では reject する。 */
export async function readDroppedFile(path: string): Promise<DesktopDroppedFileContent> {
  return requireBridge().readDroppedFile(path);
}

/**
 * 外部 URL を OS 既定ブラウザーで開く。ブラウザ・PWA では `noopener,noreferrer` 付きの新規タブで開く。
 * `http:` / `https:` 以外や認証情報入りの URL は reject する。
 */
export async function openExternalUrl(url: string): Promise<void> {
  const href = validateExternalUrl(url);
  if (!href) throw new Error(`unsupported external url: ${url}`);
  const value = bridge();
  if (value) {
    await value.openExternalUrl(href);
    return;
  }
  window.open(href, "_blank", "noopener,noreferrer");
}

/** `fs.read_file` の結果を Blob 化する。本文を持たない（メタデータのみ）場合や Base64 が壊れている場合は `null`。 */
export function readResultToBlob(result: FsReadFileResult): Blob | null {
  const type = result.mime_type ?? "application/octet-stream";
  if (result.data_base64 != null) {
    let binary: string;
    try {
      binary = atob(result.data_base64);
    } catch {
      return null;
    }
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
    return new Blob([bytes], { type });
  }
  if (result.content != null) {
    return new Blob([result.content], { type: result.mime_type ?? "text/plain;charset=utf-8" });
  }
  return null;
}

/** 保存ファイル名からパス区切り・制御文字・OS 禁止文字を `_` へ置換する。空・`.`・`..` は `download`。 */
export function sanitizeFileName(name: string): string {
  const cleaned = name.replace(/[\\/<>:"|?*\u0000-\u001F\u007F-\u009F]/g, "_").trim();
  return cleaned === "" || cleaned === "." || cleaned === ".." ? "download" : cleaned;
}

/** Blob を指定ファイル名（サニタイズ済み）でブラウザ保存する。 */
export function saveBlob(blob: Blob, fileName: string): void {
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  try {
    anchor.href = url;
    anchor.download = sanitizeFileName(fileName);
    anchor.rel = "noopener";
    document.body.appendChild(anchor);
    anchor.click();
  } finally {
    anchor.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 0);
  }
}

/**
 * ワークスペース境界内のファイルを `fs.read_file` で全量取得して保存する。
 * 上限超過で途中までしか読めない場合や本文を取得できない場合は reject する。
 */
export async function downloadWorkspaceFile(
  rpc: RpcCaller,
  params: Pick<FsReadFileParams, "workspace_id" | "session_id" | "path">,
): Promise<void> {
  const result = await rpc("fs.read_file", {
    ...params,
    max_bytes: DOWNLOAD_MAX_BYTES,
    include_binary_base64: true,
  });
  const blob = result.truncated ? null : readResultToBlob(result);
  if (!blob) throw new Error(`file too large to download: ${result.file_name}`);
  saveBlob(blob, result.file_name);
}
