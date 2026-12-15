import "./about-notices.css";
import brand from "virtual:nexum-brand";
import { useEffect, useRef } from "react";
import { useTranslation } from "react-i18next";
import { checkForUpdates, refreshUpdaterState, shouldShowUpdatePill, useUpdater } from "../desktop-updater";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { FailureNotice, Modal, Section } from "../views/RemotePwaShared";
import { useAction } from "./useAction";

const SAFE_URL = /^https?:\/\//i;
const DEFAULT_NOTICES_URL = "/third-party-notices.html";
const UNSAFE_URL_CHARS = /[\s\x00-\x1f\x7f]/;

/** 通知 URL が安全な http(s) URL またはルート相対パスであることを検証し、不正値は既定 URL へフォールバックする。 */
export function safeNoticesUrl(raw?: string): string {
  if (typeof raw !== "string" || raw.length === 0 || UNSAFE_URL_CHARS.test(raw)) {
    return DEFAULT_NOTICES_URL;
  }
  if (raw.startsWith("/")) {
    if (raw.startsWith("//") || raw.includes("\\")) {
      return DEFAULT_NOTICES_URL;
    }
    try {
      const parsed = new URL(raw, "https://nexum.invalid");
      return parsed.origin === "https://nexum.invalid" ? raw : DEFAULT_NOTICES_URL;
    } catch {
      return DEFAULT_NOTICES_URL;
    }
  }
  if (SAFE_URL.test(raw)) {
    try {
      const parsed = new URL(raw);
      return parsed.protocol === "http:" || parsed.protocol === "https:" ? raw : DEFAULT_NOTICES_URL;
    } catch {
      return DEFAULT_NOTICES_URL;
    }
  }
  return DEFAULT_NOTICES_URL;
}

interface AboutNoticesModalProps {
  onClose: () => void;
  /** サードパーティライセンス通知の URL。既定は Web 配信物と同一オリジンの静的アセット。 */
  noticesUrl?: string;
  /** 更新が見つかったときにアップデートモーダルを開く。デスクトップ版でだけ呼ばれる。 */
  onOpenUpdater?: () => void;
}

/** デスクトップ版の更新状態と手動確認ボタン。アップデータが無効・未提供なら何も描画しない。 */
function UpdateStatus({ onOpenUpdater }: { onOpenUpdater?: () => void }) {
  const { t } = useTranslation();
  const state = useUpdater();
  const action = useAction();
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    void refreshUpdaterState().catch(() => {});
    return () => {
      mountedRef.current = false;
    };
  }, []);
  if (!state?.enabled) return null;
  const check = () =>
    action.run(async () => {
      const next = await checkForUpdates();
      if (mountedRef.current && shouldShowUpdatePill(next)) onOpenUpdater?.();
    });
  return (
    <>
      <dt>{t("about.update")}</dt>
      <dd className="about-update">
        {shouldShowUpdatePill(state) ? (
          <button type="button" className="button primary" onClick={() => onOpenUpdater?.()}>
            {t("about.openUpdateModal", { version: state.availableVersion ?? "" })}
          </button>
        ) : (
          <button
            type="button"
            className="button"
            disabled={action.pending || state.status === "checking"}
            onClick={() => void check()}
          >
            {t(state.status === "checking" ? "updater.phase.checking" : "about.checkForUpdates")}
          </button>
        )}
        {state.status === "up_to_date" && (
          <span className="muted" role="status">
            {t("updater.upToDate", { version: state.currentVersion })}
          </span>
        )}
        {state.status === "error" && (
          <span className="about-update-error" role="alert">
            {t("updater.errorTitle")}
            {state.errorMessage && `: ${formatUserErrorMessage(state.errorMessage)}`}
          </span>
        )}
        {action.failure !== null && <FailureNotice failure={action.failure} />}
      </dd>
    </>
  );
}

/** アプリ情報とサードパーティライセンス通知を表示するモーダル。通知はスクリプト無効のサンドボックス iframe で表示する。 */
export default function AboutNoticesModal({
  onClose,
  noticesUrl = DEFAULT_NOTICES_URL,
  onOpenUpdater,
}: AboutNoticesModalProps) {
  const { t } = useTranslation();
  const safeUrl = safeNoticesUrl(noticesUrl);
  return (
    <Modal title={t("about.title", { app: brand.appName })} onClose={onClose}>
      <div className="about-notices" data-about-notices-root="">
        <Section title={t("about.appInfo")}>
          <dl className="about-fields">
            <dt>{t("about.name")}</dt>
            <dd>{brand.appName}</dd>
            <dt>{t("about.version")}</dt>
            <dd className="mono">v{brand.version}</dd>
            <dt>{t("about.license")}</dt>
            <dd>MIT License</dd>
            <dt>{t("about.repository")}</dt>
            <dd className="mono">
              {SAFE_URL.test(brand.repoUrl) ? (
                <a href={brand.repoUrl} target="_blank" rel="noopener noreferrer">
                  {brand.repoUrl}
                </a>
              ) : (
                brand.repoUrl
              )}
            </dd>
            <UpdateStatus onOpenUpdater={onOpenUpdater} />
          </dl>
        </Section>
        <Section title={t("about.thirdPartyNotices")}>
          <iframe className="about-notices-frame" sandbox="" title={t("about.thirdPartyNotices")} src={safeUrl} />
          <a className="about-notices-open" href={safeUrl} target="_blank" rel="noopener noreferrer">
            {t("about.openInNewTab")}
          </a>
        </Section>
      </div>
    </Modal>
  );
}
