import { useEffect, useRef, useState, type FormEvent } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import i18n from "../i18n";
import { Icon } from "../components/icons";
import { isPeerScopedId } from "../core-store/coreStore";
import type { RpcCaller } from "../daemon-client";
import {
  isDesktopShellAvailable,
  openExternalUrl,
  openLocalHtmlInBrowser,
  validateExternalUrl,
} from "../desktop-shell";
import { baseName } from "../file-viewer/fileLinkParser";
import { FileViewerIcon } from "../file-viewer/fileViewerIcons";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { OpenViewsSidebar, type OpenViewsSidebarProps } from "../open-views/OpenViewsSidebar";
import { copyToClipboard } from "../rich-message/clipboardFormatters";
import { buildSandboxedSrcDoc } from "../rich-message/HtmlSandboxBlock";
import {
  claimNativeBrowserSlot,
  elementBounds,
  isNativeBrowserAvailable,
  nativeBrowser,
  releaseNativeBrowser,
  subscribeNativeBrowserEvents,
} from "./desktopBrowserBridge";
import "./integrated-browser.css";

export type IntegratedBrowserSource =
  | { kind: "url"; url: string }
  | { kind: "local_html"; workspaceId: string; sessionId?: string; path: string };

export interface IntegratedBrowserModalProps {
  source: IntegratedBrowserSource;
  /** ローカル HTML 表示時の `fs.read_file` 呼び出しに使う。 */
  rpc?: RpcCaller;
  onClose: () => void;
  /** 指定時のみヘッダに最小化（`—`）ボタンを表示する。押下時はネイティブ子 WebView を先に隠す。 */
  onMinimize?: () => void;
  /** 指定時のみモーダル左側に開いているビュー一覧サイドバーを表示する。 */
  openViews?: OpenViewsSidebarProps;
  /** ネイティブ子 WebView 内のナビゲーションで現在 URL が変わったとき（`updateBrowserViewMeta` 連携用）。 */
  onUrlChange?: (url: string) => void;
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

interface NativeNav {
  url: string | null;
  canGoBack: boolean;
  canGoForward: boolean;
  loading: boolean;
}

const INITIAL_NATIVE_NAV: NativeNav = { url: null, canGoBack: false, canGoForward: false, loading: false };

/**
 * ネイティブ子 WebView 操作・遮断の失敗を翻訳済み文言へ正規化する。
 * シェルが返す内部コード（`daemon_port_blocked` 等）や生の英語メッセージは表示しない。
 */
function formatNativeError(error: unknown): string {
  const code = error instanceof Error ? error.message : String(error);
  if (code === "daemon_port_blocked") return formatUserErrorMessage({ code: "ssrf_blocked" });
  if (code === "invalid_scheme" || code === "credentials_not_allowed") return String(i18n.t("integratedBrowser.invalidUrl"));
  return String(i18n.t("error.generic"));
}

type LocalState = { status: "loading" } | { status: "loaded"; srcDoc: string } | { status: "error"; message: string };

/**
 * 戻る/進む・アドレスバーを持つアプリ内統合ブラウザー（遅延チャンク）。
 * デスクトップシェルでは外部 URL をネイティブ子 WebView で表示し、それ以外は sandbox iframe へ縮退する。
 */
export function IntegratedBrowserModal({
  source,
  rpc,
  onClose,
  onMinimize,
  openViews,
  onUrlChange,
}: IntegratedBrowserModalProps) {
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
  const [nativeNav, setNativeNav] = useState<NativeNav>(INITIAL_NATIVE_NAV);
  const viewportRef = useRef<HTMLDivElement>(null);
  const onUrlChangeRef = useRef(onUrlChange);
  /** 子 WebView が現在表示中（開いた・遷移確定した）URL。未表示・非表示なら `null`。 */
  const lastNativeUrlRef = useRef<string | null>(null);
  /** ネイティブ表示のマウント中か。アンマウント後に解決した `open()` を追撃解放する判定に使う。 */
  const nativeActiveRef = useRef(false);
  const nativeSlotRef = useRef<symbol | null>(null);
  const desktop = isDesktopShellAvailable();
  const native = source.kind === "url" && isNativeBrowserAvailable();

  // 表示元が差し替わったら履歴・アドレス・本文を新しい表示元へ揃える（描画中の同期リセット）。
  // 子 WebView 内の遷移を `onUrlChange` 経由で親が反映しただけの場合は、戻る/進む状態を保つ。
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
    if (!initialUrl || initialUrl !== nativeNav.url) setNativeNav(INITIAL_NATIVE_NAV);
  }

  const currentUrl = native ? (nativeNav.url ?? initialUrl) : (history.entries[history.index] ?? null);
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
        if (!cancelled) setLocal({ status: "error", message: formatUserErrorMessage(error) });
      });
    return () => {
      cancelled = true;
    };
  }, [localPath, localWorkspaceId, localSessionId, rpc, reloadNonce, t]);

  useEffect(() => {
    onUrlChangeRef.current = onUrlChange;
  }, [onUrlChange]);

  // ネイティブ子 WebView の矩形追従・イベント購読。外れる時（アンマウント・local_html 切替）は必ず隠すか破棄する。
  useEffect(() => {
    const slot = viewportRef.current;
    if (!native || !slot) return;
    const slotToken = claimNativeBrowserSlot();
    nativeSlotRef.current = slotToken;
    nativeActiveRef.current = true;
    const syncBounds = () => {
      void nativeBrowser.setBounds(elementBounds(slot)).catch(() => {});
    };
    const observer = new ResizeObserver(syncBounds);
    observer.observe(slot);
    window.addEventListener("resize", syncBounds);
    const unsubscribe = subscribeNativeBrowserEvents((event) => {
      if (event.kind === "navigated") {
        lastNativeUrlRef.current = event.url;
        setActionError(null);
        setNativeNav((prev) => ({ ...prev, url: event.url, canGoBack: event.canGoBack, canGoForward: event.canGoForward }));
        setAddress(event.url);
        setInvalid(false);
        onUrlChangeRef.current?.(event.url);
      } else if (event.kind === "loading") {
        setNativeNav((prev) => ({ ...prev, loading: event.loading }));
      } else {
        setActionError(formatNativeError(event.reason));
      }
    });
    return () => {
      observer.disconnect();
      window.removeEventListener("resize", syncBounds);
      unsubscribe();
      nativeActiveRef.current = false;
      lastNativeUrlRef.current = null;
      nativeSlotRef.current = null;
      void releaseNativeBrowser(slotToken).catch(() => {});
    };
  }, [native]);

  const openNative = (url: string, slot: Element) => {
    const slotToken = nativeSlotRef.current ?? undefined;
    lastNativeUrlRef.current = url;
    let cancelled = false;
    nativeBrowser.open(url, elementBounds(slot)).then(
      () => {
        if (!nativeActiveRef.current) void releaseNativeBrowser(slotToken).catch(() => {});
      },
      (error: unknown) => {
        if (!cancelled && nativeActiveRef.current) setActionError(formatNativeError(error));
      },
    );
    return () => {
      cancelled = true;
    };
  };

  useEffect(() => {
    const slot = viewportRef.current;
    if (!native || !slot) return;
    if (!initialUrl) {
      // 不正 URL へ切り替えたときは直前のページを残さない。
      lastNativeUrlRef.current = null;
      void nativeBrowser.setVisible(false).catch(() => {});
      return;
    }
    // 子 WebView 内の遷移結果を親が `source.url` へ反映しただけなら再読込しない。
    if (initialUrl === lastNativeUrlRef.current) return;
    return openNative(initialUrl, slot);
  }, [native, initialUrl]);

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

  const reportAction = (error: unknown) => setActionError(formatUserErrorMessage(error));
  const reportNative = (error: unknown) => setActionError(formatNativeError(error));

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
    if (native) {
      setActionError(null);
      const slot = viewportRef.current;
      // 不正 URL で隠した後など子 WebView が表示中でなければ、開き直して表示する。
      if (!lastNativeUrlRef.current && slot) openNative(next, slot);
      else void nativeBrowser.navigate(next).catch(reportNative);
      return;
    }
    setHistory((prev) => {
      const entries = [...prev.entries.slice(0, prev.index + 1), next];
      return { entries, index: entries.length - 1 };
    });
    onUrlChangeRef.current?.(next);
  };

  const go = (delta: number) => {
    if (native) {
      void (delta < 0 ? nativeBrowser.goBack() : nativeBrowser.goForward()).catch(reportNative);
      return;
    }
    const index = history.index + delta;
    const next = history.entries[index];
    if (!next) return;
    setHistory({ ...history, index });
    setAddress(next);
    setInvalid(false);
    onUrlChangeRef.current?.(next);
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
    action?.catch(reportAction);
  };

  const copyLink = async () => {
    const value = source.kind === "url" ? currentUrl : source.path;
    if (value && (await copyToClipboard(value))) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    }
  };

  const reload = () => {
    if (native) {
      void nativeBrowser.reload().catch(reportNative);
      return;
    }
    setReloadNonce((prev) => prev + 1);
  };

  const minimize = () => {
    if (native) void nativeBrowser.setVisible(false).catch(() => {});
    onMinimize?.();
  };

  const canBack = native ? nativeNav.canGoBack : source.kind === "url" && history.index > 0;
  const canForward = native ? nativeNav.canGoForward : source.kind === "url" && history.index < history.entries.length - 1;
  // ピアのローカル HTML は自端末に無いため、OS 既定ブラウザーでは開かせない（sandbox 表示は継続）。
  const peerLocal = source.kind === "local_html" && isPeerScopedId(source.workspaceId);
  const canOpenDefault = source.kind === "url" ? Boolean(currentUrl) : desktop && !peerLocal;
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
        data-native-browser={native ? "true" : undefined}
        onClick={(event) => event.stopPropagation()}
      >
        {openViews && <OpenViewsSidebar {...openViews} />}
        <div className="ib-column">
          <header className="ib-bar">
            <button
              type="button"
              className="ib-icon-btn"
              disabled={!canBack}
              aria-label={t("integratedBrowser.back")}
              title={t("integratedBrowser.back")}
              onClick={() => go(-1)}
            >
              <FileViewerIcon name="arrowLeft" />
            </button>
            <button
              type="button"
              className="ib-icon-btn"
              disabled={!canForward}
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
              aria-busy={native && nativeNav.loading ? "true" : undefined}
              onClick={reload}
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
              title={
                canOpenDefault
                  ? t("integratedBrowser.openExternal")
                  : peerLocal
                    ? t("fileViewer.peerLocalOnlyHint")
                    : t("fileViewer.desktopOnlyHint")
              }
              onClick={openDefault}
            >
              <span>{t("integratedBrowser.openExternal")}</span>
              <FileViewerIcon name="externalLink" />
            </button>
            {onMinimize && (
              <button
                type="button"
                className="ib-icon-btn"
                aria-label={t("openViews.minimize")}
                title={t("openViews.minimize")}
                onClick={minimize}
              >
                <Icon name="winMinimize" />
              </button>
            )}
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
          {source.kind === "url" && !native && currentUrl && (
            <div className="ib-banner" role="note">
              <span>{t("integratedBrowser.embedNotice")}</span>
              <button type="button" className="ib-banner-action" onClick={openDefault}>
                {t("integratedBrowser.openExternal")}
              </button>
            </div>
          )}

          <div className="ib-body">
            {native ? (
              <div ref={viewportRef} className="nx-ib-native-slot" data-loading={nativeNav.loading ? "true" : undefined} />
            ) : source.kind === "url" ? (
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
        </div>
      </section>
    </div>,
    document.body,
  );
}

export default IntegratedBrowserModal;
