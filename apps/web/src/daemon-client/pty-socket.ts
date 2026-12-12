import type { NexumBootstrapConfig, PtyWsClientControl } from "@nexum/rpc-types";

/** 入力 Binary フレーム 1 枚あたりの上限。 */
export const PTY_INPUT_CHUNK_BYTES = 64 * 1024;
/** 接続確立前に保留できる送信量の上限。超過時は古いフレームから破棄する。 */
export const PTY_PENDING_MAX_BYTES = 256 * 1024;
/** `resize` の `cols` / `rows` に送る値の上限（`u16`）。 */
const PTY_MAX_DIMENSION = 65535;

export interface PtySocketHandlers {
  /** PTY 出力（初回フレームはスクロールバックのスナップショット）。 */
  onOutput(data: Uint8Array): void;
  onExit(exitCode: number | undefined): void;
  onClose?(): void;
}

type Frame = string | Uint8Array<ArrayBuffer>;

export interface PtySocket {
  sendInput(data: string | Uint8Array<ArrayBuffer>): void;
  sendResize(cols: number, rows: number): void;
  close(): void;
}

export function buildPtyWsUrl(config: NexumBootstrapConfig, ptyId: string): string {
  const url = new URL(`/ws/pty/${encodeURIComponent(ptyId)}`, config.daemon_ws_url);
  if (config.auth_token) url.searchParams.set("token", config.auth_token);
  return url.toString();
}

const encoder = new TextEncoder();

function frameBytes(frame: Frame): number {
  return typeof frame === "string" ? frame.length : frame.byteLength;
}

function clampDimension(value: number): number {
  return Math.max(1, Math.min(PTY_MAX_DIMENSION, Math.floor(value)));
}

/** `exited` 制御の `exit_code` を取り出す。それ以外の Text フレームは `null`。 */
function parseExit(text: string): { exitCode: number | undefined } | null {
  let control: unknown;
  try {
    control = JSON.parse(text);
  } catch {
    return null;
  }
  if (typeof control !== "object" || control === null) return null;
  const { type, exit_code: exitCode } = control as { type?: unknown; exit_code?: unknown };
  if (type !== "exited") return null;
  if (exitCode == null) return { exitCode: undefined };
  return typeof exitCode === "number" && Number.isFinite(exitCode) ? { exitCode } : null;
}

/**
 * `GET /ws/pty/{pty_id}` へ接続し、Binary フレームを PTY 入出力、Text フレームを制御 JSON として扱う。
 *
 * 接続確立前の送信は `PTY_PENDING_MAX_BYTES` まで保留して確立時にまとめて送出し、切断後は破棄する。
 * `close` 後のハンドラ呼び出しは行わない。
 */
export function connectPtySocket(
  config: NexumBootstrapConfig,
  ptyId: string,
  handlers: PtySocketHandlers,
): PtySocket {
  const socket = new WebSocket(buildPtyWsUrl(config, ptyId));
  socket.binaryType = "arraybuffer";
  let pending: Frame[] | null = [];
  let pendingBytes = 0;

  const send = (frame: Frame) => {
    if (pending) {
      pending.push(frame);
      pendingBytes += frameBytes(frame);
      while (pendingBytes > PTY_PENDING_MAX_BYTES && pending.length > 0) {
        pendingBytes -= frameBytes(pending.shift()!);
      }
    } else if (socket.readyState === WebSocket.OPEN) {
      socket.send(frame);
    }
  };

  socket.onopen = () => {
    const queued = pending ?? [];
    pending = null;
    for (const frame of queued) socket.send(frame);
  };
  socket.onmessage = (event: MessageEvent<unknown>) => {
    if (typeof event.data === "string") {
      const exit = parseExit(event.data);
      if (exit) handlers.onExit(exit.exitCode);
    } else if (event.data instanceof ArrayBuffer) {
      handlers.onOutput(new Uint8Array(event.data));
    }
  };
  socket.onclose = () => {
    pending = null;
    handlers.onClose?.();
  };

  return {
    sendInput(data) {
      const bytes = typeof data === "string" ? encoder.encode(data) : data;
      for (let offset = 0; offset < bytes.length; offset += PTY_INPUT_CHUNK_BYTES) {
        send(bytes.subarray(offset, offset + PTY_INPUT_CHUNK_BYTES));
      }
    },
    sendResize(cols, rows) {
      if (!Number.isFinite(cols) || !Number.isFinite(rows)) return;
      const control: PtyWsClientControl = { type: "resize", cols: clampDimension(cols), rows: clampDimension(rows) };
      send(JSON.stringify(control));
    },
    close() {
      socket.onopen = socket.onmessage = socket.onclose = null;
      pending = null;
      socket.close();
    },
  };
}
