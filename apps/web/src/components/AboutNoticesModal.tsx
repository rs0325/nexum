import "./about-notices.css";
import brand from "virtual:nexum-brand";
import { useTranslation } from "react-i18next";
import { Modal, Section } from "../views/RemotePwaShared";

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
}

/** アプリ情報とサードパーティライセンス通知を表示するモーダル。通知はスクリプト無効のサンドボックス iframe で表示する。 */
export default function AboutNoticesModal({ onClose, noticesUrl = DEFAULT_NOTICES_URL }: AboutNoticesModalProps) {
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
