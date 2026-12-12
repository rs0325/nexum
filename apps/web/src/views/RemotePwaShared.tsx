import "./remote-pwa.css";
import { useEffect, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { RpcErrorNotice } from "../panels/remoteShared";

/** 背景クリックと Escape で閉じるモーダル。遅延ロードの遠隔設定・セッション移植画面で共有する。 */
export function Modal({ title, onClose, children }: { title: string; onClose: () => void; children: ReactNode }) {
  const { t } = useTranslation();
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);
  return (
    <div className="rpwa-backdrop" onClick={onClose}>
      <section
        className="rpwa-modal"
        role="dialog"
        aria-modal="true"
        aria-label={title}
        onClick={(event) => event.stopPropagation()}
      >
        <header className="rpwa-modal-header">
          <h2>{title}</h2>
          <button type="button" className="icon-button ghost" aria-label={t("common.close")} onClick={onClose}>
            <Icon name="x" />
          </button>
        </header>
        <div className="rpwa-modal-body">{children}</div>
      </section>
    </div>
  );
}

export function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="rpwa-section">
      <h3>{title}</h3>
      {children}
    </section>
  );
}

/** WebAuthn・通知許可の取り消しは理由を翻訳して示し、それ以外は RPC エラーとして表示する。 */
export function FailureNotice({ failure }: { failure: unknown }) {
  const { t } = useTranslation();
  if (failure instanceof DOMException && failure.name === "NotAllowedError") {
    return (
      <div className="rp-error" role="alert">
        <strong>{t("remoteAuth.cancelled")}</strong>
      </div>
    );
  }
  return <RpcErrorNotice failure={failure} />;
}
