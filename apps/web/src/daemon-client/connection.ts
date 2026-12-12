import type { NexumBootstrapConfig, SystemInfoResult, WsServerEnvelope } from "@nexum/rpc-types";
import { DaemonRpcError, DaemonUnauthorizedError, callRpc, fetchHealth } from "./http";

export type ConnectionStatus =
  | "unconfigured"
  | "connecting"
  | "connected"
  | "reconnecting"
  | "unauthorized"
  | "error";

export interface ConnectionSnapshot {
  status: ConnectionStatus;
  info: SystemInfoResult | null;
  /** 最新の稼働時間。ハートビート受信ごとに更新する。 */
  uptimeMs: number | null;
  lastSeqId: number;
  lastHeartbeatAt: number | null;
  /** 連続失敗回数。接続確立で 0 に戻る。 */
  retryAttempt: number;
  nextRetryAt: number | null;
  lastError: string | null;
}

const BASE_RETRY_MS = 1_000;
const MAX_RETRY_MS = 30_000;

export function retryDelayMs(attempt: number): number {
  return Math.min(BASE_RETRY_MS * 2 ** (attempt - 1), MAX_RETRY_MS);
}

/** `last_seq_id` は再接続時（`lastSeqId > 0`）だけ付与する。 */
export function buildWsUrl(config: NexumBootstrapConfig, lastSeqId: number): string {
  const url = new URL(config.daemon_ws_url);
  url.searchParams.set("token", config.auth_token);
  if (lastSeqId > 0) url.searchParams.set("last_seq_id", String(lastSeqId));
  return url.toString();
}

/**
 * `nexumd` との接続（/health → system.info → /ws 購読）を管理する。
 *
 * ブラウザの WebSocket はハンドシェイクの HTTP ステータスを公開しないため、
 * 未認証は再接続のたびに行う `system.info` 呼び出しの 401 で検知する。
 * `subscribe` / `getSnapshot` は React の `useSyncExternalStore` にそのまま渡せる。
 */
export class DaemonConnection {
  private snapshot: ConnectionSnapshot;
  private readonly listeners = new Set<() => void>();
  private socket: WebSocket | null = null;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  /** `stop` / 手動再接続で古い非同期処理の結果を破棄するための世代番号。 */
  private generation = 0;

  constructor(readonly config: NexumBootstrapConfig | null) {
    this.snapshot = {
      status: config ? "connecting" : "unconfigured",
      info: null,
      uptimeMs: null,
      lastSeqId: 0,
      lastHeartbeatAt: null,
      retryAttempt: 0,
      nextRetryAt: null,
      lastError: null,
    };
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  getSnapshot = (): ConnectionSnapshot => this.snapshot;

  start(): void {
    if (!this.config) return;
    this.teardown();
    void this.connect(this.generation);
  }

  stop(): void {
    this.teardown();
  }

  /** 待機中のバックオフを破棄し、即座に接続をやり直す。 */
  reconnect(): void {
    if (!this.config) return;
    this.teardown();
    this.update({ retryAttempt: 0, nextRetryAt: null });
    void this.connect(this.generation);
  }

  private teardown(): void {
    this.generation++;
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    if (this.socket) {
      this.socket.onmessage = this.socket.onclose = null;
      this.socket.close();
      this.socket = null;
    }
  }

  private update(patch: Partial<ConnectionSnapshot>): void {
    this.snapshot = { ...this.snapshot, ...patch };
    for (const listener of this.listeners) listener();
  }

  private async connect(generation: number): Promise<void> {
    const config = this.config!;
    this.update({ status: this.snapshot.retryAttempt > 0 ? "reconnecting" : "connecting", nextRetryAt: null });
    try {
      await fetchHealth(config.daemon_http_url);
      const info = await callRpc<SystemInfoResult>(config, "system.info");
      if (generation !== this.generation) return;
      this.update({ info, uptimeMs: info.uptime_ms });
      this.openSocket(config, generation);
    } catch (err) {
      if (generation !== this.generation) return;
      if (err instanceof DaemonUnauthorizedError) {
        this.update({ status: "unauthorized", lastError: null });
      } else if (err instanceof DaemonRpcError) {
        this.update({ status: "error", lastError: err.message });
      } else {
        this.scheduleRetry(err instanceof Error ? err.message : String(err));
      }
    }
  }

  private openSocket(config: NexumBootstrapConfig, generation: number): void {
    const socket = new WebSocket(buildWsUrl(config, this.snapshot.lastSeqId));
    this.socket = socket;
    socket.onmessage = (message) => {
      const envelope = JSON.parse(String(message.data)) as WsServerEnvelope;
      const lastSeqId = Math.max(this.snapshot.lastSeqId, envelope.seq_id);
      if (envelope.event.type === "connected") {
        this.update({ status: "connected", lastSeqId, retryAttempt: 0, lastError: null });
      } else {
        this.update({ lastSeqId, uptimeMs: envelope.event.uptime_ms, lastHeartbeatAt: envelope.timestamp_ms });
      }
    };
    socket.onclose = () => {
      if (generation !== this.generation) return;
      this.socket = null;
      this.scheduleRetry("websocket closed");
    };
  }

  private scheduleRetry(reason: string): void {
    const retryAttempt = this.snapshot.retryAttempt + 1;
    const delay = retryDelayMs(retryAttempt);
    const generation = this.generation;
    this.update({ status: "reconnecting", retryAttempt, nextRetryAt: Date.now() + delay, lastError: reason });
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      void this.connect(generation);
    }, delay);
  }
}
