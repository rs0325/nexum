import type { RemoteAuthStatusResponse } from "@nexum/rpc-types";
import { useEffect, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import brand from "virtual:nexum-brand";
import { useAction } from "../components/useAction";
import { createPasskey, getPasskey, isWebAuthnSupported, remoteAuthApi } from "../daemon-client/remote-auth";
import { FailureNotice } from "./RemotePwaShared";

interface RemoteAuthGateProps {
  /** `#pair=<token>` から回収したトークン。指定時は表示と同時に引き換える。 */
  pairingToken: string | null;
  /** 端末失効（WS Close `4401`）で戻ってきたか。 */
  revoked: boolean;
  onAuthenticated: () => void;
}

/**
 * 遠隔 PWA の認証画面。ペアリングトークンを登録チケットへ引き換え、端末名を付けて Passkey を登録する。
 * 登録済み Passkey がある場合はワンタップのログインも表示する。
 */
export default function RemoteAuthGate({ pairingToken, revoked, onAuthenticated }: RemoteAuthGateProps) {
  const { t } = useTranslation();
  const [status, setStatus] = useState<RemoteAuthStatusResponse | null>(null);
  const [token, setToken] = useState("");
  const [ticket, setTicket] = useState<string | null>(null);
  const [deviceName, setDeviceName] = useState("");
  const action = useAction();
  const supported = isWebAuthnSupported();

  useEffect(() => {
    void remoteAuthApi.status().then(setStatus, () => {});
  }, []);

  const redeem = (value: string) =>
    action.run(async () => {
      const result = await remoteAuthApi.redeemPairing({ token: value });
      setToken("");
      setTicket(result.registration_ticket);
      setDeviceName(result.device_label_hint ?? "");
    });

  // 実行中の再呼び出しは `useAction` が弾くため、StrictMode の再実行でも単回使用トークンを二重に引き換えない。
  useEffect(() => {
    if (pairingToken) void redeem(pairingToken);
  }, [pairingToken]);

  const register = (event: FormEvent) => {
    event.preventDefault();
    const name = deviceName.trim();
    if (!supported || !ticket || !name) return;
    void action.run(async () => {
      const start = await remoteAuthApi.registerStart({ registration_ticket: ticket, device_name: name });
      const credential = await createPasskey(start.public_key);
      await remoteAuthApi.registerFinish({ challenge_id: start.challenge_id, device_name: name, credential });
      onAuthenticated();
    });
  };

  const restart = () => {
    action.clearError();
    setTicket(null);
    setDeviceName("");
  };

  const login = () =>
    action.run(async () => {
      const start = await remoteAuthApi.loginStart();
      const credential = await getPasskey(start.public_key);
      await remoteAuthApi.loginFinish({ challenge_id: start.challenge_id, credential });
      onAuthenticated();
    });

  return (
    <div className="page">
      <main className="content rpwa-gate" data-remote-auth-gate-root="">
        <section className="card rpwa-gate-card">
          <header className="card-header">
            <h2>{t("remoteAuth.title", { app: brand.appName })}</h2>
          </header>
          <div className="rpwa-gate-body">
            {revoked && (
              <p className="notice" data-tone="error" role="alert">
                {t("remoteAuth.revoked")}
              </p>
            )}
            {!supported && (
              <p className="notice" data-tone="error" role="alert">
                {t("remoteAuth.unsupported")}
              </p>
            )}
            {ticket ? (
              <form className="rpwa-form" onSubmit={register}>
                <label>
                  <span>{t("remoteAuth.deviceName")}</span>
                  <input
                    required
                    autoFocus
                    value={deviceName}
                    placeholder={t("remoteAuth.deviceNamePlaceholder")}
                    onChange={(e) => setDeviceName(e.target.value)}
                  />
                </label>
                <button
                  type="submit"
                  className="button primary"
                  disabled={!supported || action.pending || !deviceName.trim()}
                >
                  {t("remoteAuth.register")}
                </button>
                <button type="button" className="button" disabled={action.pending} onClick={restart}>
                  {t("remoteAuth.restart")}
                </button>
              </form>
            ) : (
              <>
                {status?.has_registered_passkeys && (
                  <button
                    type="button"
                    className="button primary rpwa-login"
                    disabled={!supported || action.pending}
                    onClick={() => void login()}
                  >
                    {t("remoteAuth.login")}
                  </button>
                )}
                <form
                  className="rpwa-form"
                  onSubmit={(event) => {
                    event.preventDefault();
                    if (!token.trim()) return;
                    void redeem(token.trim());
                  }}
                >
                  <label>
                    <span>{t("remoteAuth.pairingToken")}</span>
                    <input
                      className="mono"
                      autoComplete="off"
                      value={token}
                      placeholder={t("remoteAuth.pairingTokenPlaceholder")}
                      onChange={(e) => setToken(e.target.value)}
                    />
                  </label>
                  <button type="submit" className="button" disabled={action.pending || !token.trim()}>
                    {t("remoteAuth.redeem")}
                  </button>
                  <p className="muted">{t("remoteAuth.pairingHint")}</p>
                </form>
              </>
            )}
            {action.failure !== null && <FailureNotice failure={action.failure} />}
          </div>
        </section>
      </main>
    </div>
  );
}
