import type { NexumBootstrapConfig, SystemInfoResult, WsServerEnvelope } from "@nexum/rpc-types";
import { isCookieMode, type BootstrapLoader } from "./bootstrap";
import { DaemonRpcError, DaemonUnauthorizedError, callRpc, fetchHealth } from "./http";
import type { RpcCaller } from "./rpc-methods";
import { formatUserErrorMessage } from "../errors/formatUserError";
import i18n from "../i18n";

export type ConnectionStatus =
  | "unconfigured"
  | "connecting"
  | "connected"
  | "reconnecting"
  | "unauthorized"
  | "error";

export interface ConnectionSnapshot {
  status: ConnectionStatus;
  config: NexumBootstrapConfig | null;
  /** ブートストラップ設定の解決が完了しているか（デスクトップ初回計測の発火条件）。 */
  bootstrapReady: boolean;
  info: SystemInfoResult | null;
  /** 最新の稼働時間。ハートビート受信ごとに更新する。 */
  uptimeMs: number | null;
  lastSeqId: number;
  lastHeartbeatAt: number | null;
  /** 連続失敗回数。接続確立で 0 に戻る。 */
  retryAttempt: number;
  nextRetryAt: number | null;
  /** 内部値を含まない表示用の直近エラー文言。 */
  lastError: string | null;
  /** 端末失効（`DEVICE_REVOKED_CLOSE_CODE`）で切断されたか。接続開始・確立で `false` に戻る。 */
  deviceRevoked?: boolean;
}

const BASE_RETRY_MS = 1_000;
const MAX_RETRY_MS = 30_000;

export function retryDelayMs(attempt: number): number {
  return Math.min(BASE_RETRY_MS * 2 ** (attempt - 1), MAX_RETRY_MS);
}

/** 端末失効でデーモンが WS を閉じるときの Close コード。受信時は `deviceRevoked` を立てる。 */
export const DEVICE_REVOKED_CLOSE_CODE = 4401;

/** `last_seq_id` は再接続時（`lastSeqId > 0`）だけ、`token` は空でない（Cookie モードでない）場合だけ付与する。 */
export function buildWsUrl(config: NexumBootstrapConfig, lastSeqId: number): string {
  const url = new URL(config.daemon_ws_url);
  if (config.auth_token) url.searchParams.set("token", config.auth_token);
  if (lastSeqId > 0) url.searchParams.set("last_seq_id", String(lastSeqId));
  return url.toString();
}

/**
 * WS 封筒を受け取って状態同期を行う購読者（正規化ストア）。
 *
 * 接続は購読者が確定した `seq_id` を `last_seq_id` として再接続時に渡し、
 * 接続先の変化で `seq_id` 系列が無効になった場合は `onSequenceReset` で通知する。
 */
export interface SyncHandler {
  resumeSeqId(): number;
  onEnvelope(envelope: WsServerEnvelope): void;
  onDisconnected(): void;
  onSequenceReset(): void;
}

function isSameConfig(a: NexumBootstrapConfig | null, b: NexumBootstrapConfig | null): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return (
    a.daemon_http_url === b.daemon_http_url &&
    a.daemon_ws_url === b.daemon_ws_url &&
    a.auth_token === b.auth_token
  );
}

/**
 * `nexumd` との接続（/health → system.info → /ws 購読）を管理する。
 *
 * ブラウザの WebSocket はハンドシェイクの HTTP ステータスを公開しないため、
 * 未認証は再接続のたびに行う `system.info` 呼び出しの 401 で検知する。
 * `subscribe` / `getSnapshot` は React の `useSyncExternalStore` にそのまま渡せる。
 */
export class DaemonConnection {
  private _config: NexumBootstrapConfig | null;
  private snapshot: ConnectionSnapshot;
  private stateSnapshot: ConnectionSnapshot;
  private readonly listeners = new Set<() => void>();
  private readonly detailListeners = new Set<() => void>();
  private socket: WebSocket | null = null;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  /** `stop` / 手動再接続で古い非同期処理の結果を破棄するための世代番号。 */
  private generation = 0;
  private sync: SyncHandler | null = null;

  constructor(
    initialConfig: NexumBootstrapConfig | null,
    private readonly bootstrapLoader?: BootstrapLoader,
  ) {
    this._config = initialConfig;
    const waitingBootstrap = initialConfig === null && bootstrapLoader != null;
    this.snapshot = {
      status: initialConfig || waitingBootstrap ? "connecting" : "unconfigured",
      config: initialConfig,
      bootstrapReady: !waitingBootstrap,
      info: null,
      uptimeMs: null,
      lastSeqId: 0,
      lastHeartbeatAt: null,
      retryAttempt: 0,
      nextRetryAt: null,
      lastError: null,
      deviceRevoked: false,
    };
    this.stateSnapshot = this.snapshot;
  }

  get config(): NexumBootstrapConfig | null {
    return this._config;
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  subscribeDetail = (listener: () => void): (() => void) => {
    this.detailListeners.add(listener);
    return () => this.detailListeners.delete(listener);
  };

  getSnapshot = (): ConnectionSnapshot => this.snapshot;

  getStateSnapshot = (): ConnectionSnapshot => this.stateSnapshot;

  /** 状態同期の購読者を登録する。1 接続につき 1 つだけ保持する。 */
  setSyncHandler(handler: SyncHandler | null): void {
    this.sync = handler;
  }

  /** 現在の接続設定で型付き RPC を呼び出す。未設定時は例外を投げる。 */
  callRpc: RpcCaller = (method, ...params) => {
    if (!this._config) return Promise.reject(new Error("daemon is not configured"));
    return callRpc(this._config, method, params[0]);
  };

  start(): void {
    this.teardown();
    if (this._config) {
      void this.connect(this.generation, false);
    } else if (this.bootstrapLoader) {
      void this.resolveInitialBootstrap(this.generation);
    }
  }

  stop(): void {
    this.teardown();
  }

  /** 待機中のバックオフを破棄し、即座に接続をやり直す（デスクトップ時は最新設定も再取得する）。 */
  reconnect(): void {
    if (this.bootstrapLoader) {
      this.teardown();
      this.update({ status: "connecting", retryAttempt: 0, nextRetryAt: null, lastError: null, deviceRevoked: false });
      if (!this._config) {
        void this.resolveInitialBootstrap(this.generation, true);
      } else {
        void this.reconnectWithBootstrapRefresh(this.generation);
      }
      return;
    }
    if (!this._config) return;
    this.teardown();
    this.update({ retryAttempt: 0, nextRetryAt: null, lastError: null, deviceRevoked: false });
    void this.connect(this.generation, false);
  }

  /**
   * Warm 再表示時などに最新のブートストラップ設定を再同期する。
   *
   * 接続先またはトークンが変化していれば `lastSeqId = 0` で即再接続し、
   * 不変でも未接続・バックオフ待機中なら即再接続する。既に接続中かつ不変なら既存 WS を維持する。
   */
  async resyncBootstrap(): Promise<void> {
    if (!this.bootstrapLoader) {
      if (this._config && this.snapshot.status !== "connected" && this.snapshot.status !== "connecting") {
        this.reconnect();
      }
      return;
    }

    const generationAtStart = this.generation;
    let fresh: NexumBootstrapConfig | null;
    try {
      fresh = await this.bootstrapLoader(true);
    } catch {
      if (
        generationAtStart === this.generation &&
        this._config &&
        this.snapshot.status !== "connected" &&
        this.snapshot.status !== "connecting"
      ) {
        this.reconnect();
      }
      return;
    }

    if (generationAtStart !== this.generation || !fresh) return;

    if (!isSameConfig(this._config, fresh)) {
      this._config = fresh;
      this.teardown();
      this.sync?.onSequenceReset();
      this.update({
        config: fresh,
        bootstrapReady: true,
        lastSeqId: 0,
        retryAttempt: 0,
        nextRetryAt: null,
        lastError: null,
        deviceRevoked: false,
      });
      void this.connect(this.generation, false);
    } else if (this.snapshot.status !== "connected" && this.snapshot.status !== "connecting") {
      this.reconnect();
    }
  }

  private async reconnectWithBootstrapRefresh(generation: number): Promise<void> {
    try {
      const fresh = await this.bootstrapLoader!(true);
      if (generation !== this.generation) return;
      if (fresh) {
        const changed = !isSameConfig(this._config, fresh);
        this._config = fresh;
        if (changed) this.sync?.onSequenceReset();
        this.update({
          config: fresh,
          bootstrapReady: true,
          ...(changed ? { lastSeqId: 0 } : {}),
          lastError: null,
        });
        void this.connect(generation, true);
        return;
      }
    } catch {
      if (generation !== this.generation) return;
    }
    if (this._config) {
      void this.connect(generation, false);
    }
  }

  private async resolveInitialBootstrap(generation: number, refresh = false): Promise<void> {
    this.update({ status: "connecting", nextRetryAt: null, deviceRevoked: false });
    try {
      const cfg = await this.bootstrapLoader!(refresh);
      if (generation !== this.generation) return;
      if (!cfg) {
        this._config = null;
        this.update({ status: "unconfigured", config: null, bootstrapReady: true, lastError: null });
        return;
      }
      this._config = cfg;
      this.update({ config: cfg, bootstrapReady: true, lastError: null });
      void this.connect(generation, false);
    } catch (err) {
      if (generation !== this.generation) return;
      this.update({
        status: "error",
        bootstrapReady: false,
        lastError: formatUserErrorMessage(err),
      });
    }
  }

  private teardown(): void {
    this.generation++;
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    if (this.socket) {
      this.socket.onmessage = this.socket.onclose = null;
      this.socket.close();
      this.socket = null;
      this.sync?.onDisconnected();
    }
  }

  private update(patch: Partial<ConnectionSnapshot>, detailOnly = false): void {
    this.snapshot = { ...this.snapshot, ...patch };
    if (!detailOnly) {
      this.stateSnapshot = this.snapshot;
      for (const listener of this.listeners) listener();
    }
    for (const listener of this.detailListeners) listener();
  }

  private async connect(generation: number, tokenRefreshed: boolean): Promise<void> {
    const config = this._config!;
    this.update({
      status: this.snapshot.retryAttempt > 0 ? "reconnecting" : "connecting",
      nextRetryAt: null,
      deviceRevoked: false,
    });
    try {
      await fetchHealth(config.daemon_http_url);
      const info = await callRpc<SystemInfoResult>(config, "system.info");
      if (generation !== this.generation) return;
      this.update({ info, uptimeMs: info.uptime_ms });
      this.openSocket(config, generation);
    } catch (err) {
      if (generation !== this.generation) return;
      if (err instanceof DaemonUnauthorizedError) {
        // Cookie モードは再取得しても同じ設定になるため、再取得せず未認証として扱う。
        if (!tokenRefreshed && this.bootstrapLoader && !isCookieMode(config)) {
          try {
            const fresh = await this.bootstrapLoader(true);
            if (generation !== this.generation) return;
            if (fresh) {
              const changed = !isSameConfig(this._config, fresh);
              this._config = fresh;
              if (changed) this.sync?.onSequenceReset();
              this.update({
                config: fresh,
                bootstrapReady: true,
                ...(changed ? { lastSeqId: 0 } : {}),
              });
              await this.connect(generation, true);
              return;
            }
          } catch {
            if (generation !== this.generation) return;
          }
        }
        this.update({ status: "unauthorized", lastError: null });
      } else if (err instanceof DaemonRpcError) {
        this.update({ status: "error", lastError: formatUserErrorMessage(err) });
      } else {
        this.scheduleRetry(formatUserErrorMessage(err));
      }
    }
  }

  private openSocket(config: NexumBootstrapConfig, generation: number): void {
    const socket = new WebSocket(buildWsUrl(config, this.sync?.resumeSeqId() ?? this.snapshot.lastSeqId));
    this.socket = socket;
    socket.onmessage = (message) => {
      let envelope: WsServerEnvelope;
      try {
        envelope = JSON.parse(String(message.data)) as WsServerEnvelope;
      } catch {
        return;
      }
      if (typeof envelope?.seq_id !== "number" || typeof envelope.event?.type !== "string") return;
      const lastSeqId = Math.max(this.snapshot.lastSeqId, envelope.seq_id);
      if (envelope.event.type === "connected") {
        this.update({ status: "connected", lastSeqId, retryAttempt: 0, lastError: null, deviceRevoked: false });
      } else if (envelope.event.type === "heartbeat") {
        this.update({ lastSeqId, uptimeMs: envelope.event.uptime_ms, lastHeartbeatAt: envelope.timestamp_ms }, true);
      } else if (lastSeqId !== this.snapshot.lastSeqId) {
        this.update({ lastSeqId }, true);
      }
      this.sync?.onEnvelope(envelope);
    };
    socket.onclose = (event) => {
      if (generation !== this.generation) return;
      this.socket = null;
      this.sync?.onDisconnected();
      // 端末失効は再接続しても回復しないため、再試行を止めて未認証として扱う。
      if (event.code === DEVICE_REVOKED_CLOSE_CODE) {
        this.update({
          status: "unauthorized",
          retryAttempt: 0,
          nextRetryAt: null,
          lastError: i18n.t("remoteAuth.revoked"),
          deviceRevoked: true,
        });
      } else {
        this.scheduleRetry(i18n.t("error.networkDisconnected"));
      }
    };
  }

  /** `reason` は表示用に整形済みの文言を渡す。 */
  private scheduleRetry(reason: string): void {
    const retryAttempt = this.snapshot.retryAttempt + 1;
    const delay = retryDelayMs(retryAttempt);
    const generation = this.generation;
    this.update({ status: "reconnecting", retryAttempt, nextRetryAt: Date.now() + delay, lastError: reason });
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      void this.connect(generation, false);
    }, delay);
  }
}
