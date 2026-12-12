import "../../../branding/theme.css";
import "./styles.css";
import "./i18n";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import {
  DaemonConnection,
  createDesktopBootstrapLoader,
  createSameOriginBootstrapLoader,
  resolveBootstrap,
  takePairingToken,
} from "./daemon-client";
import { takeAttentionDeepLink } from "./deep-link";
import { applyTheme, storedTheme } from "./theme";

// ペアリングトークンは他の処理より先に URL と履歴から消去する。
const pairingToken = takePairingToken();
const initialAttentionId = takeAttentionDeepLink();

applyTheme(storedTheme());

const initialBootstrap = resolveBootstrap();
const desktopLoader = createDesktopBootstrapLoader();
// デスクトップ注入も環境変数も無ければ、nexumd が同一オリジンで配信する PWA として接続を試みる。
const sameOrigin = !initialBootstrap && !desktopLoader;
const connection = new DaemonConnection(initialBootstrap, sameOrigin ? createSameOriginBootstrapLoader() : desktopLoader);

if (sameOrigin && "serviceWorker" in navigator) {
  void navigator.serviceWorker.register("/sw.js").catch(() => {});
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App connection={connection} pairingToken={pairingToken} initialAttentionId={initialAttentionId} />
  </StrictMode>,
);
