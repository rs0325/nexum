import "./remote-panels.css";
import type { ErrorCode, RemoteTargetRecord } from "@nexum/rpc-types";
import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useAction } from "../components/useAction";
import { useCore, useCoreState } from "../core-store";
import { DaemonRpcError } from "../daemon-client/http";

export function rpcErrorCode(failure: unknown): ErrorCode | undefined {
  return failure instanceof DaemonRpcError ? failure.rpcError.code : undefined;
}

/** RPC エラーを翻訳済みの要約とデーモンの本文に分けて表示する。 */
export function RpcErrorNotice({ failure }: { failure: unknown }) {
  const { t } = useTranslation();
  if (failure === null || failure === undefined) return null;
  const code = rpcErrorCode(failure);
  const message = failure instanceof DaemonRpcError ? failure.rpcError.message : failure instanceof Error ? failure.message : String(failure);
  return (
    <div className="rp-error" role="alert" data-code={code}>
      {code && <strong>{t(`error.${code}`)}</strong>}
      <span className="mono">{message}</span>
    </div>
  );
}

/** ワークスペースから見えるターゲット（グローバルと、このワークスペース限定）。 */
export function useVisibleTargets(workspaceId: string): RemoteTargetRecord[] {
  const targets = useCoreState((s) => s.remoteTargets);
  return useMemo(() => targets.filter((t) => !t.workspace_id || t.workspace_id === workspaceId), [targets, workspaceId]);
}

/** `intervalMs` ごとに更新される現在時刻。残り TTL の表示に使う。 */
export function useNow(intervalMs = 1000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), intervalMs);
    return () => clearInterval(timer);
  }, [intervalMs]);
  return now;
}

/** 1〜65535 の整数として読めるポート番号。読めなければ `null`。 */
export function parsePort(raw: string): number | null {
  const n = Number(raw);
  return raw.trim() !== "" && Number.isInteger(n) && n >= 1 && n <= 65535 ? n : null;
}

/**
 * 最新の要求だけを反映する非同期操作。新しい `run` か `reset` で、それ以前の要求の応答・エラー・実行中状態を破棄する。
 * 古い要求の完了を待たずに次の要求を出せる。アンマウント後の応答では状態を更新しない。
 */
export function useLatestRequest() {
  const generation = useRef(0);
  const mountedRef = useRef(true);
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<unknown>(null);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  const run = async <T,>(request: () => Promise<T>, apply: (result: T) => void): Promise<void> => {
    const id = ++generation.current;
    const latest = () => mountedRef.current && id === generation.current;
    setPending(true);
    setFailure(null);
    try {
      const result = await request();
      if (latest()) apply(result);
    } catch (err) {
      if (latest()) setFailure(err);
    } finally {
      if (latest()) setPending(false);
    }
  };
  const reset = () => {
    generation.current += 1;
    setPending(false);
    setFailure(null);
  };
  return { run, reset, pending, failure };
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

export function formatTime(ms: number | undefined): string {
  return ms === undefined ? "—" : new Date(ms).toLocaleString();
}

/** `lease.revoke` で強制回収する。実行中は無効化し、失敗はボタン横に表示する。 */
export function RevokeLeaseButton({ leaseId, onRevoked }: { leaseId: string; onRevoked?: () => void }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const action = useAction();
  const revoke = async () => {
    if (await action.run(() => store.revokeLease(leaseId))) onRevoked?.();
  };
  return (
    <span className="rp-revoke nodrag nopan">
      <button
        type="button"
        className="button danger"
        disabled={action.pending}
        onPointerDown={(e) => e.stopPropagation()}
        onMouseDown={(e) => e.stopPropagation()}
        onClick={(e) => {
          e.stopPropagation();
          void revoke();
        }}
      >
        {action.pending ? t("leases.revoking") : t("leases.revoke")}
      </button>
      {action.failure !== null && <RpcErrorNotice failure={action.failure} />}
    </span>
  );
}
