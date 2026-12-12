import type { ProviderKeyStatus } from "@nexum/rpc-types";
import { useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useAction } from "../components/useAction";
import { useCore, useCoreState } from "../core-store";
import { StudioError } from "./StudioError";

/**
 * 1 プロバイダ分のキー登録行。入力値は送信時点で空文字へ戻し、ストアにも DOM にも残さない。
 * 登録済みキーを読み出す手段は設けない。
 */
function ProviderKeyRow({ status, disabled }: { status: ProviderKeyStatus; disabled: boolean }) {
  const { t, i18n } = useTranslation();
  const { store } = useCore();
  const [value, setValue] = useState("");
  const action = useAction();
  const usesKeyring = status.auth_scheme === "keyring_api_key";

  const submit = (event: FormEvent) => {
    event.preventDefault();
    const apiKey = value;
    setValue("");
    void action.run(() => store.setProviderKey(status.provider_id, apiKey));
  };

  const remove = () => {
    if (window.confirm(t("secret.deleteConfirm", { name: status.display_name }))) {
      void action.run(() => store.deleteProviderKey(status.provider_id));
    }
  };

  return (
    <li className="hs-key" data-configured={status.configured}>
      <div className="hs-key-head">
        <span className="hs-key-name">{status.display_name}</span>
        {usesKeyring ? (
          <span className={status.configured ? "tag accent" : "tag"}>
            {t(status.configured ? "secret.configured" : "secret.notConfigured")}
          </span>
        ) : (
          <span className="tag">{t(`secret.scheme.${status.auth_scheme}`)}</span>
        )}
      </div>
      {status.updated_at_ms !== undefined && (
        <p className="hs-hint">
          {t("secret.updatedAt", { time: new Date(status.updated_at_ms).toLocaleString(i18n.resolvedLanguage) })}
        </p>
      )}
      {usesKeyring && (
        <form className="hs-key-form" onSubmit={submit}>
          <input
            type="password"
            autoComplete="off"
            spellCheck={false}
            className="mono"
            aria-label={t("secret.keyLabel", { name: status.display_name })}
            placeholder={t(status.configured ? "secret.replacePlaceholder" : "secret.keyPlaceholder")}
            disabled={disabled || action.pending}
            value={value}
            onChange={(e) => setValue(e.target.value)}
          />
          <button type="submit" className="button" disabled={disabled || action.pending || !value}>
            {t("secret.save")}
          </button>
          {status.configured && (
            <button
              type="button"
              className="icon-button ghost"
              aria-label={t("secret.delete", { name: status.display_name })}
              title={t("secret.delete", { name: status.display_name })}
              disabled={disabled || action.pending}
              onClick={remove}
            >
              <Icon name="trash" />
            </button>
          )}
        </form>
      )}
      <StudioError failure={action.failure} />
    </li>
  );
}

export function HarnessProviderKeys({ loaded, loadFailure }: { loaded: boolean; loadFailure: unknown }) {
  const { t } = useTranslation();
  const statuses = useCoreState((s) => s.providerKeyStatuses);
  const available = useCoreState((s) => s.providerKeyBackendAvailable);
  const reason = useCoreState((s) => s.providerKeyBackendReason);
  return (
    <section className="hs-section" aria-labelledby="hs-keys-title">
      <header className="hs-section-header">
        <h2 id="hs-keys-title">{t("secret.title")}</h2>
      </header>
      <p className="hs-hint hs-pad">{t("secret.description")}</p>
      <StudioError failure={loadFailure} />
      {loaded && !available && (
        <div className="hs-banner" role="alert">
          <strong>{t("secret.backendUnavailable")}</strong>
          {reason && <span className="mono">{reason}</span>}
        </div>
      )}
      {loaded && statuses.length === 0 && <p className="hs-hint hs-pad">{t("secret.empty")}</p>}
      <ul className="hs-keys">
        {statuses.map((status) => (
          <ProviderKeyRow key={status.provider_id} status={status} disabled={!available} />
        ))}
      </ul>
    </section>
  );
}
