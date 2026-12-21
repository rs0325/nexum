import type { HealthResponse, JsonRpcError, JsonRpcResponse, NexumBootstrapConfig } from "@nexum/rpc-types";

/** 認証トークンが拒否された（HTTP 401 または `unauthorized`）。再試行しても回復しない。 */
export class DaemonUnauthorizedError extends Error {
  constructor() {
    super("unauthorized");
    this.name = "DaemonUnauthorizedError";
  }
}

/** デーモンが JSON-RPC エラーを返した。通信は成立しているため自動再試行しない。 */
export class DaemonRpcError extends Error {
  constructor(readonly rpcError: JsonRpcError) {
    super(`${rpcError.code}: ${rpcError.message}`);
    this.name = "DaemonRpcError";
  }
}

let nextRpcId = 1;

/** `GET /health` で到達性を確認する。HTTP エラーは通常の `Error` として投げる。 */
export async function fetchHealth(httpUrl: string): Promise<HealthResponse> {
  const res = await fetch(`${httpUrl}/health`);
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return (await res.json()) as HealthResponse;
}

/**
 * 認証付き `POST /api/rpc` で `method` を呼び出し、`result` を返す。`params` 省略時は送信しない。
 *
 * トークンが空（同一オリジン Cookie モード）の場合は `Authorization` ヘッダを付けず Cookie だけで認証する。
 */
export async function callRpc<TResult, TParams = unknown>(
  config: NexumBootstrapConfig,
  method: string,
  params?: TParams,
): Promise<TResult> {
  const res = await fetch(`${config.daemon_http_url}/api/rpc`, {
    method: "POST",
    credentials: "same-origin",
    headers: {
      "Content-Type": "application/json",
      ...(config.auth_token ? { Authorization: `Bearer ${config.auth_token}` } : {}),
    },
    body: JSON.stringify({ jsonrpc: "2.0", id: nextRpcId++, method, params }),
  });
  const body: JsonRpcResponse = await res.json().catch((err) => {
    if (res.ok) throw err;
  });
  if (body?.error?.code) {
    if (body.error.code === "unauthorized") throw new DaemonUnauthorizedError();
    throw new DaemonRpcError(body.error);
  }
  if (res.status === 401) throw new DaemonUnauthorizedError();
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return body.result as TResult;
}
