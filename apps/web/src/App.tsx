import brand from "virtual:nexum-brand";
import { useEffect, useState, useSyncExternalStore, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { ConnectionSnapshot, ConnectionStatus, DaemonConnection } from "./daemon-client";
import { LANGUAGES } from "./i18n";
import { applyTheme, storedTheme, type Theme } from "./theme";
import { notifyUiReady, notifyWarmReady } from "./ui-ready";

function formatUptime(ms: number): string {
  const total = Math.floor(ms / 1000);
  const days = Math.floor(total / 86_400);
  const clock = [Math.floor(total / 3600) % 24, Math.floor(total / 60) % 60, total % 60]
    .map((n) => String(n).padStart(2, "0"))
    .join(":");
  return days > 0 ? `${days}d ${clock}` : clock;
}

/** `enabled` の間だけ 1 秒ごとに現在時刻を更新する。 */
function useNow(enabled: boolean): number {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!enabled) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [enabled]);
  return now;
}

function LogoMark() {
  return (
    <svg className="logo" viewBox="0 0 24 24" aria-hidden="true">
      <circle cx="6" cy="6" r="2.5" />
      <circle cx="18" cy="6" r="2.5" />
      <circle cx="12" cy="18" r="2.5" />
      <path d="M8 7.5 10.8 16M16 7.5 13.2 16M8.5 6h7" />
    </svg>
  );
}

function ThemeIcon({ theme }: { theme: Theme }) {
  return (
    <svg viewBox="0 0 24 24" aria-hidden="true">
      {theme === "dark" ? (
        <path d="M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5Z" />
      ) : (
        <>
          <circle cx="12" cy="12" r="4" />
          <path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" />
        </>
      )}
    </svg>
  );
}

function StatusPill({ status }: { status: ConnectionStatus }) {
  const { t } = useTranslation();
  return (
    <span className="status-pill" data-status={status} role="status">
      <span className="status-dot" aria-hidden="true" />
      <span className="status-daemon">{brand.daemonName}</span>
      {t(`status.${status}`)}
    </span>
  );
}

function Field({ label, children, mono }: { label: string; children: ReactNode; mono?: boolean }) {
  return (
    <div className="field">
      <dt>{label}</dt>
      <dd className={mono ? "mono" : undefined}>{children}</dd>
    </div>
  );
}

function Notice({ snapshot }: { snapshot: ConnectionSnapshot }) {
  const { t } = useTranslation();
  const daemon = brand.daemonName;
  const host = `127.0.0.1:${brand.defaultDaemonPort}`;
  switch (snapshot.status) {
    case "unconfigured":
      return (
        <section className="notice" data-tone="neutral">
          <h2>{t("notice.unconfiguredTitle", { daemon })}</h2>
          <p>{t("notice.unconfiguredBody")}</p>
          <pre className="code">
            {`VITE_NEXUM_DAEMON_HTTP_URL=http://${host}\nVITE_NEXUM_DAEMON_WS_URL=ws://${host}/ws\nVITE_NEXUM_AUTH_TOKEN=<daemon.token>`}
          </pre>
          <p className="muted">{t("notice.unconfiguredToken", { daemon })}</p>
        </section>
      );
    case "unauthorized":
      return (
        <section className="notice" data-tone="error">
          <h2>{t("notice.unauthorizedTitle")}</h2>
          <p>{t("notice.unauthorizedBody", { daemon })}</p>
        </section>
      );
    case "reconnecting":
      return (
        <section className="notice" data-tone="attention">
          <h2>{t("notice.reconnectingTitle", { daemon })}</h2>
          <p>{t("notice.reconnectingBody", { daemon })}</p>
        </section>
      );
    case "error":
      return (
        <section className="notice" data-tone="error">
          <h2>{t("notice.errorTitle", { daemon })}</h2>
          <p className="mono">{snapshot.lastError}</p>
        </section>
      );
    default:
      return null;
  }
}

/** M0 ステータスシェル。`nexumd` 接続状態とデーモン情報を表示する。 */
export function App({ connection }: { connection: DaemonConnection }) {
  const { t, i18n } = useTranslation();
  const snapshot = useSyncExternalStore(connection.subscribe, connection.getSnapshot);
  const [theme, setTheme] = useState(storedTheme);
  const now = useNow(snapshot.nextRetryAt !== null);
  const unknown = t("daemon.unknown");
  const { info, config, bootstrapReady } = snapshot;

  useEffect(() => {
    connection.start();
    return () => connection.stop();
  }, [connection]);

  useEffect(() => {
    if (!bootstrapReady) return;
    const frame = requestAnimationFrame(notifyUiReady);
    return () => cancelAnimationFrame(frame);
  }, [bootstrapReady]);

  useEffect(() => {
    const subscribeWarm = window.__NEXUM_ON_WARM_SHOWN__;
    if (typeof subscribeWarm !== "function") return;
    const pendingCancels = new Set<() => void>();
    const unsubscribe = subscribeWarm(({ reopenSeq, hiddenBench }) => {
      void connection.resyncBootstrap();
      if (hiddenBench === true) {
        let cancel: () => void;
        const timer = setTimeout(() => {
          pendingCancels.delete(cancel);
          notifyWarmReady(reopenSeq);
        }, 0);
        cancel = () => clearTimeout(timer);
        pendingCancels.add(cancel);
      } else {
        let cancel: () => void;
        const frame = requestAnimationFrame(() => {
          pendingCancels.delete(cancel);
          notifyWarmReady(reopenSeq);
        });
        cancel = () => cancelAnimationFrame(frame);
        pendingCancels.add(cancel);
      }
    });
    return () => {
      unsubscribe();
      for (const cancel of pendingCancels) cancel();
      pendingCancels.clear();
    };
  }, [connection]);

  const toggleTheme = () => {
    const next: Theme = theme === "dark" ? "light" : "dark";
    applyTheme(next);
    setTheme(next);
  };

  return (
    <div className="shell">
      <header className="topbar">
        <div className="brand">
          <LogoMark />
          <span className="brand-name">{brand.appName}</span>
          <span className="badge mono">v{brand.version}</span>
        </div>
        <div className="topbar-actions">
          <StatusPill status={snapshot.status} />
          <div className="segmented" role="group" aria-label={t("header.language")}>
            {LANGUAGES.map((lang) => (
              <button
                key={lang}
                type="button"
                lang={lang}
                aria-pressed={i18n.resolvedLanguage === lang}
                onClick={() => void i18n.changeLanguage(lang)}
              >
                {t(`language.${lang}`)}
              </button>
            ))}
          </div>
          <button
            type="button"
            className="icon-button"
            aria-label={t(theme === "dark" ? "header.themeToLight" : "header.themeToDark")}
            title={t(theme === "dark" ? "header.themeToLight" : "header.themeToDark")}
            onClick={toggleTheme}
          >
            <ThemeIcon theme={theme} />
          </button>
        </div>
      </header>

      <main className="content">
        <Notice snapshot={snapshot} />
        <div className="cards">
          <section className="card">
            <header className="card-header">
              <h2>{t("daemon.title")}</h2>
            </header>
            <dl className="fields">
              <Field label={t("daemon.name")} mono>
                {info?.daemon_name ?? brand.daemonName}
              </Field>
              <Field label={t("daemon.version")} mono>
                {info ? `v${info.version}` : unknown}
              </Field>
              <Field label={t("daemon.pid")} mono>
                {info?.pid ?? unknown}
              </Field>
              <Field label={t("daemon.uptime")} mono>
                {snapshot.uptimeMs === null ? unknown : formatUptime(snapshot.uptimeMs)}
              </Field>
              <Field label={t("daemon.lastSeqId")} mono>
                {snapshot.lastSeqId > 0 ? snapshot.lastSeqId : unknown}
              </Field>
              <Field label={t("daemon.lastHeartbeat")} mono>
                {snapshot.lastHeartbeatAt === null
                  ? unknown
                  : new Date(snapshot.lastHeartbeatAt).toLocaleTimeString(i18n.resolvedLanguage)}
              </Field>
            </dl>
          </section>

          <section className="card">
            <header className="card-header">
              <h2>{t("connection.title")}</h2>
              <button
                type="button"
                className="button"
                disabled={snapshot.status === "unconfigured"}
                onClick={() => connection.reconnect()}
              >
                <svg viewBox="0 0 24 24" aria-hidden="true">
                  <path d="M20 11a8 8 0 1 0-2.3 5.7M20 4v7h-7" />
                </svg>
                {t("connection.reconnect")}
              </button>
            </header>
            <dl className="fields">
              <Field label={t("connection.httpUrl")} mono>
                {config?.daemon_http_url ?? unknown}
              </Field>
              <Field label={t("connection.wsUrl")} mono>
                {config?.daemon_ws_url ?? unknown}
              </Field>
              <Field label={t("connection.attempt")} mono>
                {snapshot.retryAttempt}
              </Field>
              <Field label={t("connection.nextRetry")} mono>
                {snapshot.nextRetryAt === null
                  ? unknown
                  : t("connection.nextRetryIn", {
                      seconds: Math.max(0, Math.ceil((snapshot.nextRetryAt - now) / 1000)),
                    })}
              </Field>
              <Field label={t("connection.lastError")} mono>
                {snapshot.lastError ?? unknown}
              </Field>
            </dl>
          </section>
        </div>
      </main>
    </div>
  );
}
