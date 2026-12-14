import type {
  DaemonEvent,
  DbProfileRecord,
  LeaseRecord,
  RemoteAuditLog,
  RemoteTargetRecord,
} from "@nexum/rpc-types";
import { act, render } from "@testing-library/react";
import type { ReactElement } from "react";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import "../i18n";

export function target(id: string, overrides: Partial<RemoteTargetRecord> = {}): RemoteTargetRecord {
  return {
    target_id: id,
    workspace_id: "w1",
    name: `gpu-${id}`,
    transport: "direct_ssh",
    host: "10.0.0.1",
    port: 22,
    default_os_user: "deploy",
    allow_subscopes: false,
    default_conflict_policy: "auto_queue",
    default_ttl_ms: 300_000,
    default_grace_period_ms: 30_000,
    auth: { kind: "ssh_agent" },
    host_key_policy: { kind: "strict_known_hosts" },
    proxy_command_argv: [],
    cloud_params: {},
    created_at_ms: 1,
    updated_at_ms: 1,
    ...overrides,
  };
}

export function lease(id: string, overrides: Partial<LeaseRecord> = {}): LeaseRecord {
  return {
    lease_id: id,
    key: { target_id: "t1", os_user: "deploy", scope: "*" },
    state: "active",
    lease_epoch: 3,
    owner_daemon_id: "d1",
    holder_label: `holder ${id}`,
    conflict_policy: "auto_queue",
    ttl_ms: 300_000,
    grace_period_ms: 30_000,
    created_at_ms: 1,
    updated_at_ms: 1,
    ...overrides,
  };
}

export function dbProfile(id: string, overrides: Partial<DbProfileRecord> = {}): DbProfileRecord {
  return {
    profile_id: id,
    workspace_id: "w1",
    name: `db ${id}`,
    engine: "postgres",
    host: "127.0.0.1",
    port: 5432,
    database_name: "app",
    tunnel: { kind: "direct" },
    read_only_mode: true,
    created_at_ms: 1,
    updated_at_ms: 1,
    ...overrides,
  };
}

export function auditLog(id: string, overrides: Partial<RemoteAuditLog> = {}): RemoteAuditLog {
  return {
    audit_id: id,
    target_id: "t1",
    os_user: "deploy",
    scope: "*",
    action: "sftp_read_file",
    command_or_path_masked: `/srv/${id}`,
    outcome: "ok",
    created_at_ms: Number(id.replace(/\D/g, "")) || 1,
    ...overrides,
  };
}

/** 未完了の Promise を外から解決できるようにする。 */
export function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

type Handler = (params: unknown) => unknown;

export const settle = () =>
  act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });

/** ハイドレーション済みのストアでパネルを描画する。`handlers` に無い RPC は失敗させる。 */
export async function mountPanel(handlers: Record<string, Handler>, ui: ReactElement) {
  const calls: { method: string; params: unknown }[] = [];
  const all: Record<string, Handler> = {
    "workspace.list": () => ({
      workspaces: [{ workspace_id: "w1", name: "repo", root_path: "/w", is_git_repo: false, created_at_ms: 1, updated_at_ms: 1 }],
    }),
    "driver.list": () => ({ drivers: [] }),
    "session.list": () => ({ sessions: [] }),
    "pty.list": () => ({ ptys: [] }),
    "attention.list": () => ({ items: [] }),
    "remote.target.list": () => ({ targets: [] }),
    "lease.list": () => ({ leases: [] }),
    ...handlers,
  };
  const rpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    const handler = all[method];
    if (!handler) throw new Error(`unexpected rpc ${method}`);
    return handler(params);
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "0.5", current_seq_id: 1 } });
  await settle();
  const view = render(<CoreProvider value={{ store, connection: { callRpc: rpc } as unknown as DaemonConnection }}>{ui}</CoreProvider>);
  await settle();
  let seq = 1;
  const emit = (event: DaemonEvent) =>
    act(() => {
      seq += 1;
      store.onEnvelope({ seq_id: seq, timestamp_ms: seq, event });
    });
  const callsOf = (method: string) => calls.filter((c) => c.method === method).map((c) => c.params);
  return { store, view, calls, callsOf, emit };
}
