import { DaemonRpcError } from "../daemon-client/http";
import { formatUserError } from "../errors/formatUserError";

/** RPC エラーを内部値（コード・本文・付加情報）を含まない翻訳済みの文言だけで表示する。 */
export function StudioError({ failure }: { failure: unknown }) {
  if (failure === null || failure === undefined) return null;
  const code = failure instanceof DaemonRpcError ? failure.rpcError.code : undefined;
  return (
    <div className="hs-error" role="alert" data-code={code}>
      <p className="hs-error-title">{formatUserError(failure).message}</p>
    </div>
  );
}
