import { useEffect, useState, type FormEvent } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import type { RpcCaller } from "../daemon-client";
import {
  isDesktopShellAvailable,
  openExternalUrl,
  openLocalHtmlInBrowser,
  validateExternalUrl,
} from "../desktop-shell";
import { baseName } from "../file-viewer/fileLinkParser";
import { FileViewerIcon } from "../file-viewer/fileViewerIcons";
import { copyToClipboard } from "../rich-message/clipboardFormatters";
import { buildSandboxedSrcDoc } from "../rich-message/HtmlSandboxBlock";
import "./integrated-browser.css";

export type IntegratedBrowserSource =
  | { kind: "url"; url: string }
  | { kind: "local_html"; workspaceId: string; sessionId?: string; path: string };

export interface IntegratedBrowserModalProps {
  source: IntegratedBrowserSource;
  /** ローカル HTML 表示時の `fs.read_file` 呼び出しに使う。 */
  rpc?: RpcCaller;
  onClose: () => void;
}

/** 外部ページ用 iframe の sandbox。`allow-same-origin` を付けず親オリジンから隔離する。 */
export const EXTERNAL_FRAME_SANDBOX = "allow-scripts allow-forms allow-popups allow-popups-to-escape-sandbox";

/**
 * アドレスバー入力を URL へ解釈する。前後空白を除き、スキーム省略時（`localhost:5173` 等の `host:port` 含む）は
 * `https://` を補う。プロトコル相対 `//` / `\\` は補完せず拒否する。
 */
export function normalizeAddressInput(input: string): string | null {
  const trimmed = input.trim();
  // `javascript:1` 等を `host:port` と誤補完しないよう、危険スキームは数字が続いても拒否する。
  if (!trimmed || /^[/\\]{2}/.test(trimmed) || /^(?:javascript|vbscript|data|file|blob|about):/i.test(trimmed)) {
    return null;
  }
  const withScheme = /^[A-Za-z][A-Za-z0-9+.-]*:(?!\d+(?:[/?#]|$))/.test(trimmed) ? trimmed : `https://${trimmed}`;
  return validateExternalUrl(withScheme);
}

interface History {
  entries: string[];
  index: number;
}

type LocalState = { status: "loading" } | { status: "loaded"; srcDoc: string } | { status: "error"; message: string };

/** 戻る/進む・アドレスバー・埋め込み拒否時の案内を持つアプリ内統合ブラウザー（遅延チャンク）。 */
export function IntegratedBrowserModal({ source, rpc, onClose }: IntegratedBrowserModalProps) {
  const { t } = useTranslation();
  const initialUrl = source.kind === "url" ? validateExternalUrl(source.url) : null;
  const initialAddress = source.kind === "url" ? (initialUrl ?? source.url) : source.path;
  const initialInvalid = source.kind === "url" && !initialUrl;
  const [history, setHistory] = useState<History>(() => ({ entries: initialUrl ? [initialUrl] : [], index: 0 }));
  const [address, setAddress] = useState(initialAddress);
  const [invalid, setInvalid] = useState(initialInvalid);
  const [reloadNonce, setReloadNonce] = useState(0);
  const [local, setLocal] = useState<LocalState>({ status: "loading" });
  const [actionError, setActionError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const desktop = isDesktopShellAvailable();

  // 表示元が差し替わったら履歴・アドレス・本文を新しい表示元へ揃える（描画中の同期リセット）。
  const sourceKey =
    source.kind === "url" ? `url:${source.url}` : `local:${source.workspaceId}:${source.sessionId ?? ""}:${source.path}`;
  const [syncedKey, setSyncedKey] = useState(sourceKey);
  if (syncedKey !== sourceKey) {
    setSyncedKey(sourceKey);
    setHistory({ entries: initialUrl ? [initialUrl] : [], index: 0 });
    setAddress(initialAddress);
    setInvalid(initialInvalid);
    setLocal({ status: "loading" });
    setActionError(null);
  }

  const currentUrl = history.entries[history.index] ?? null;
  const localPath = source.kind === "local_html" ? source.path : null;
  const localWorkspaceId = source.kind === "local_html" ? source.workspaceId : null;
  const localSessionId = source.kind === "local_html" ? source.sessionId : undefined;

  useEffect(() => {
    if (localPath === null || localWorkspaceId === null) return;
    if (!rpc) {
      setLocal({ status: "error", message: t("fileViewer.desktopOnlyHint") });
      return;
    }
    let cancelled = false;
    setLocal({ status: "loading" });
    rpc("fs.read_file", {
      workspace_id: localWorkspaceId,
      ...(localSessionId ? { session_id: localSessionId } : {}),
      path: localPath,
      include_binary_base64: false,
    })
      .then((result) => {
        if (!cancelled) setLocal({ status: "loaded", srcDoc: buildSandboxedSrcDoc(result.content ?? "", "html") });
      })
      .catch((error: unknown) => {
        if (!cancelled) setLocal({ status: "error", message: error instanceof Error ? error.message : String(error) });
      });
    return () => {
      cancelled = true;
    };
  }, [localPath, localWorkspaceId, localSessionId, rpc, reloadNonce, t]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229) return;
      if (event.key !== "Escape") return;
      // 子のコンテキストメニューは自身の Escape 処理で閉じる。
      if (document.querySelector(".nx-context-menu")) return;
      event.preventDefault();
      event.stopPropagation();
      onClose();
    };
    window.addEventListener("keydown", onKeyDown, { capture: true });
    return () => window.removeEventListener("keydown", onKeyDown, { capture: true });
  }, [onClose]);

  const navigate = (event: FormEvent) => {
    event.preventDefault();
    if (source.kind !== "url") return;
    const next = normalizeAddressInput(address);
    if (!next) {
      setInvalid(true);
      return;
    }
    setInvalid(false);
    setAddress(next);
    setHistory((prev) => {
      const entries = [...prev.entries.slice(0, prev.index + 1), next];
      return { entries, index: entries.length - 1 };
    });
  };

  const go = (delta: number) => {
    const index = history.index + delta;
    const next = history.entries[index];
    if (!next) return;
    setHistory({ ...history, index });
    setAddress(next);
    setInvalid(false);
  };

  const openDefault = () => {
    setActionError(null);
    const action =
      source.kind === "url"
        ? currentUrl
          ? openExternalUrl(currentUrl)
          : null
        : openLocalHtmlInBrowser({
            workspaceId: source.workspaceId,
            ...(source.sessionId ? { sessionId: source.sessionId } : {}),
            path: source.path,
          });
    action?.catch((error: unknown) => setActionError(error instanceof Error ? error.message : String(error)));
  };

  const copyLink = async () => {
    const value = source.kind === "url" ? currentUrl : source.path;
    if (value && (await copyToClipboard(value))) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    }
  };

  const canOpenDefault = source.kind === "url" ? Boolean(currentUrl) : desktop;
  const title = source.kind === "url" ? t("integratedBrowser.title") : baseName(source.path);

  return createPortal(
    <div className="ib-backdrop" onClick={onClose}>
      <section
        className="ib-modal"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        data-integrated-browser-modal-root="true"
        data-source-kind={source.kind}
        onClick={(event) => event.stopPropagation()}
      >
        <header className="ib-bar">
          <button
            type="button"
            className="ib-icon-btn"
            disabled={source.kind !== "url" || history.index <= 0}
            aria-label={t("integratedBrowser.back")}
            title={t("integratedBrowser.back")}
            onClick={() => go(-1)}
          >
            <FileViewerIcon name="arrowLeft" />
          </button>
          <button
            type="button"
            className="ib-icon-btn"
            disabled={source.kind !== "url" || history.index >= history.entries.length - 1}
            aria-label={t("integratedBrowser.forward")}
            title={t("integratedBrowser.forward")}
            onClick={() => go(1)}
          >
            <FileViewerIcon name="arrowRight" />
          </button>
          <button
            type="button"
            className="ib-icon-btn"
            aria-label={t("integratedBrowser.reload")}
            title={t("integratedBrowser.reload")}
            onClick={() => setReloadNonce((prev) => prev + 1)}
          >
            <Icon name="refresh" />
          </button>
          <form className="ib-address" onSubmit={navigate}>
            {source.kind === "local_html" && <span className="ib-badge">{t("integratedBrowser.localHtmlBadge")}</span>}
            <input
              type="text"
              value={address}
              readOnly={source.kind !== "url"}
              spellCheck={false}
              aria-label={t("integratedBrowser.title")}
              aria-invalid={invalid}
              onChange={(event) => setAddress(event.target.value)}
            />
          </form>
          <button
            type="button"
            className="ib-icon-btn"
            aria-label={t("integratedBrowser.copyLink")}
            title={t("integratedBrowser.copyLink")}
            onClick={() => void copyLink()}
          >
            {copied ? <Icon name="check" /> : <FileViewerIcon name="link" />}
          </button>
          <button
            type="button"
            className="ib-open-external"
            disabled={!canOpenDefault}
            title={canOpenDefault ? t("integratedBrowser.openExternal") : t("fileViewer.desktopOnlyHint")}
            onClick={openDefault}
          >
            <span>{t("integratedBrowser.openExternal")}</span>
            <FileViewerIcon name="externalLink" />
          </button>
          <button
            type="button"
            className="ib-icon-btn"
            aria-label={t("common.close")}
            title={t("common.close")}
            onClick={onClose}
          >
            <Icon name="x" />
          </button>
        </header>

        {invalid && (
          <div className="ib-banner ib-banner-error" role="alert">
            {t("integratedBrowser.invalidUrl")}
          </div>
        )}
        {actionError && (
          <div className="ib-banner ib-banner-error" role="alert">
            {actionError}
          </div>
        )}
        {source.kind === "url" && currentUrl && (
          <div className="ib-banner" role="note">
            <span>{t("integratedBrowser.embedNotice")}</span>
            <button type="button" className="ib-banner-action" onClick={openDefault}>
              {t("integratedBrowser.openExternal")}
            </button>
          </div>
        )}

        <div className="ib-body">
          {source.kind === "url" ? (
            currentUrl && (
              <iframe
                key={`${history.index}-${reloadNonce}`}
                className="ib-frame"
                title={currentUrl}
                src={currentUrl}
                sandbox={EXTERNAL_FRAME_SANDBOX}
                referrerPolicy="no-referrer"
              />
            )
          ) : local.status === "loaded" ? (
            <iframe className="ib-frame" title={source.path} sandbox="" referrerPolicy="no-referrer" srcDoc={local.srcDoc} />
          ) : local.status === "error" ? (
            <div className="ib-state ib-state-error" role="alert">
              {t("fileViewer.loadFailed", { message: local.message })}
            </div>
          ) : (
            <div className="ib-state">{t("fileViewer.loading")}</div>
          )}
        </div>
      </section>
    </div>,
    document.body,
  );
}

export default IntegratedBrowserModal;
