import "./update-modal.css";
import brand from "virtual:nexum-brand";
import { useEffect, useRef } from "react";
import { useTranslation } from "react-i18next";
import { useCoreState } from "../core-store";
import { formatUserErrorMessage } from "../errors/formatUserError";
import {
  checkForUpdates,
  downloadAndInstallUpdate,
  downloadPercent,
  LOCKED_PHASES,
  refreshUpdaterState,
  useUpdater,
} from "../desktop-updater";
import { formatBytes } from "../panels/remoteShared";
import { FailureNotice, Modal, Section } from "../views/RemotePwaShared";
import { useAction } from "./useAction";

const noop = () => {};

/** リポジトリ URL から最新リリースページの URL を作る。ホスト無し・資格情報付き・`https:` 以外は `null`。クエリとフラグメントは捨てる。 */
export function releasesUrl(repoUrl: string): string | null {
  let base: URL;
  try {
    base = new URL(repoUrl.trim());
  } catch {
    return null;
  }
  if (base.protocol !== "https:" || base.hostname.length === 0 || base.username !== "" || base.password !== "") {
    return null;
  }
  base.pathname = `${base.pathname.replace(/\/+$/, "")}/releases/latest`;
  base.search = "";
  base.hash = "";
  return base.href;
}

function formatPubDate(raw: string, language: string | undefined): string {
  const date = new Date(raw);
  return Number.isNaN(date.getTime()) ? raw : new Intl.DateTimeFormat(language, { dateStyle: "medium" }).format(date);
}

function Progress({ state }: { state: UpdaterStateSnapshot }) {
  const { t } = useTranslation();
  const percent = downloadPercent(state);
  const downloaded = formatBytes(state.downloadedBytes);
  return (
    <div className="update-progress">
      <progress
        max={100}
        value={percent ?? undefined}
        aria-label={t("updater.progressLabel")}
      />
      <span className="mono muted">
        {percent === null || state.totalBytes === null
          ? t("updater.progressBytes", { downloaded })
          : t("updater.progressPercent", { percent, downloaded, total: formatBytes(state.totalBytes) })}
      </span>
    </div>
  );
}

function PhaseLine({ text, busy = true }: { text: string; busy?: boolean }) {
  return (
    <p className="update-phase" role="status">
      {busy && <span className="update-spinner" aria-hidden="true" />}
      {text}
    </p>
  );
}

/**
 * デスクトップ版の更新確認・適用モーダル。リリースノートはプレーンテキストとして描画する。
 * デーモン停止・インストール・再起動の間は閉じる操作を無効化する。
 * 稼働中のエージェント・ターミナルがあれば、デーモン切替後もワーカー側で継続実行されることを示す。
 * `initialSnapshot` は自動確認などで取得済みの状態で、渡された場合は状態の再取得を待たずに即時描画する。
 * 初回マウント時の値だけを使い、以後の再描画で渡し直された値は参照しない。
 * 手動確認・適用の結果は共有ストア経由でトップバー・モバイルナビへ反映される。
 */
export default function UpdateModal({
  onClose,
  initialSnapshot = null,
}: {
  onClose: () => void;
  initialSnapshot?: UpdaterStateSnapshot | null;
}) {
  const { t, i18n } = useTranslation();
  const initialSnapshotRef = useRef(initialSnapshot);
  const state = useUpdater() ?? initialSnapshotRef.current;
  const runningAgentCount = useCoreState(
    (s) => Object.values(s.sessions).filter((sess) => sess.status === "running").length,
  );
  const activeTerminalCount = useCoreState(
    (s) => Object.values(s.ptys).filter((pty) => !pty.exited && pty.info.alive).length,
  );
  const preserving = runningAgentCount > 0 || activeTerminalCount > 0;
  const action = useAction();
  const rootRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (initialSnapshotRef.current === null) void refreshUpdaterState().catch(() => {});
  }, []);
  const locked = state !== null && LOCKED_PHASES.includes(state.status);
  useEffect(() => {
    if (!locked) return;
    const close = rootRef.current?.closest(".rpwa-modal")?.querySelector<HTMLButtonElement>(".rpwa-modal-header button");
    if (!close) return;
    close.disabled = true;
    close.setAttribute("aria-disabled", "true");
    return () => {
      close.disabled = false;
      close.removeAttribute("aria-disabled");
    };
  }, [locked]);
  const releases = releasesUrl(brand.repoUrl);
  const checkAgain = (
    <button type="button" className="button" disabled={action.pending} onClick={() => void action.run(checkForUpdates)}>
      {t("updater.checkAgain")}
    </button>
  );
  const retry = () =>
    action.run(() =>
      state?.availableVersion && state.canAutoInstall ? downloadAndInstallUpdate() : checkForUpdates(),
    );

  const body = (s: UpdaterStateSnapshot) => {
    switch (s.status) {
      case "checking":
        return <PhaseLine text={t("updater.phase.checking")} />;
      case "available":
        return s.canAutoInstall ? (
          <div className="update-actions">
            <button
              type="button"
              className="button primary"
              disabled={action.pending}
              onClick={() => void action.run(downloadAndInstallUpdate)}
            >
              {t("updater.downloadAndInstall")}
            </button>
            {checkAgain}
          </div>
        ) : (
          <div className="update-portable">
            <p>{t("updater.portableNotice")}</p>
            <div className="update-actions">
              {releases && (
                <a className="button primary" href={releases} target="_blank" rel="noopener noreferrer">
                  {t("updater.openReleases")}
                </a>
              )}
              {checkAgain}
            </div>
          </div>
        );
      case "downloading":
        return (
          <>
            <PhaseLine text={t("updater.phase.downloading")} />
            <Progress state={s} />
          </>
        );
      case "verifying":
        return <PhaseLine text={t("updater.phase.verifying")} />;
      case "shutting_down_daemon":
        return (
          <PhaseLine
            text={t(preserving ? "updater.shuttingDownDaemonPreserving" : "updater.phase.shuttingDownDaemon", {
              daemon: brand.daemonName,
            })}
          />
        );
      case "installing":
        return <PhaseLine text={t("updater.phase.installing")} />;
      case "restarting":
        return <PhaseLine text={t("updater.phase.restarting", { app: brand.appName })} />;
      case "error":
        return (
          <div className="update-error" role="alert">
            <strong>{t("updater.errorTitle")}</strong>
            {s.errorMessage && <span>{formatUserErrorMessage(s.errorMessage)}</span>}
            <div>
              <button type="button" className="button" disabled={action.pending} onClick={() => void retry()}>
                {t("updater.retry")}
              </button>
            </div>
          </div>
        );
      default:
        return (
          <div className="update-current">
            {s.status === "up_to_date" && (
              <PhaseLine text={t("updater.upToDate", { version: s.currentVersion })} busy={false} />
            )}
            <div>
              <button
                type="button"
                className="button"
                disabled={action.pending || !s.enabled}
                onClick={() => void action.run(checkForUpdates)}
              >
                {t("updater.checkAgain")}
              </button>
            </div>
          </div>
        );
    }
  };

  return (
    <Modal title={t("updater.title", { app: brand.appName })} onClose={locked ? noop : onClose}>
      <div ref={rootRef} className="update-modal" data-update-modal-root="" data-locked={locked}>
        {state === null ? (
          <Section title={t("about.update")}>
            <PhaseLine text={t("updater.phase.checking")} />
          </Section>
        ) : (
          <>
            <Section title={t("about.version")}>
              <p className="update-versions mono">
                {state.availableVersion
                  ? t("updater.versionTransition", { current: state.currentVersion, latest: state.availableVersion })
                  : `v${state.currentVersion}`}
              </p>
              {state.pubDate && (
                <p className="muted">
                  {t("updater.publishedAt", { date: formatPubDate(state.pubDate, i18n.resolvedLanguage) })}
                </p>
              )}
            </Section>
            {state.availableVersion && (
              <Section title={t("updater.releaseNotes")}>
                <pre className="update-notes">{state.releaseNotes?.trim() || t("updater.noReleaseNotes")}</pre>
              </Section>
            )}
            <Section title={t("about.update")}>
              {preserving && (
                <p className="notice" role="status" data-testid="update-worker-continuity-notice">
                  {t("updater.workerContinuityNotice", { agents: runningAgentCount, terminals: activeTerminalCount })}
                </p>
              )}
              {body(state)}
              {action.failure !== null && <FailureNotice failure={action.failure} />}
            </Section>
          </>
        )}
      </div>
    </Modal>
  );
}
