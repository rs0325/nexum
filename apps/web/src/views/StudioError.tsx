import { useTranslation } from "react-i18next";
import { DaemonRpcError } from "../daemon-client/http";

/** RPC エラーをコード・本文・付加情報に分けて表示する。 */
export function StudioError({ failure }: { failure: unknown }) {
  const { t } = useTranslation();
  if (failure === null) return null;
  if (!(failure instanceof DaemonRpcError)) {
    return (
      <div className="hs-error" role="alert">
        <p className="mono">{failure instanceof Error ? failure.message : String(failure)}</p>
      </div>
    );
  }
  const { code, message, data } = failure.rpcError;
  return (
    <div className="hs-error" role="alert" data-code={code}>
      <p className="hs-error-title">
        <span>{t(`error.${code}`)}</span>
        <code className="mono">{code}</code>
      </p>
      <p className="mono">{message}</p>
      {data !== undefined && <pre className="mono">{JSON.stringify(data, null, 2)}</pre>}
    </div>
  );
}
