import type { NexumBootstrapConfig } from "@nexum/rpc-types";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PTY_INPUT_CHUNK_BYTES, PTY_PENDING_MAX_BYTES, buildPtyWsUrl, connectPtySocket } from "./pty-socket";

const config: NexumBootstrapConfig = {
  daemon_http_url: "http://127.0.0.1:47820",
  daemon_ws_url: "ws://127.0.0.1:47820/ws",
  auth_token: "tok/en",
};

class FakePtySocket {
  static OPEN = 1;
  static latest: FakePtySocket;
  readyState = 0;
  binaryType = "blob";
  sent: (string | Uint8Array)[] = [];
  closed = false;
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer | string }) => void) | null = null;
  onclose: (() => void) | null = null;

  constructor(readonly url: string) {
    FakePtySocket.latest = this;
  }

  send(frame: string | Uint8Array) {
    this.sent.push(typeof frame === "string" ? frame : new Uint8Array(frame));
  }

  close() {
    this.closed = true;
  }

  open() {
    this.readyState = 1;
    this.onopen?.();
  }

  serverClose() {
    this.readyState = 3;
    this.onclose?.();
  }
}

/** 実行環境の `ArrayBuffer` で Binary フレームを作る（Node の TextEncoder は別 realm を返すため）。 */
function binary(text: string): ArrayBuffer {
  return Uint8Array.from(new TextEncoder().encode(text)).buffer;
}

describe("connectPtySocket", () => {
  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakePtySocket);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("/ws/pty/{pty_id} にトークン付きで接続し arraybuffer を受信する", () => {
    expect(buildPtyWsUrl(config, "p/1")).toBe("ws://127.0.0.1:47820/ws/pty/p%2F1?token=tok%2Fen");
    connectPtySocket(config, "p1", { onOutput: vi.fn(), onExit: vi.fn() });
    expect(FakePtySocket.latest.url).toBe("ws://127.0.0.1:47820/ws/pty/p1?token=tok%2Fen");
    expect(FakePtySocket.latest.binaryType).toBe("arraybuffer");
  });

  it("Binary フレームを出力として、Text フレームを exited 制御として配送する", () => {
    const onOutput = vi.fn();
    const onExit = vi.fn();
    connectPtySocket(config, "p1", { onOutput, onExit });
    const snapshot = binary("scrollback$ ");
    FakePtySocket.latest.onmessage?.({ data: snapshot });
    expect(Array.from(onOutput.mock.calls[0][0] as Uint8Array)).toEqual(Array.from(new Uint8Array(snapshot)));

    FakePtySocket.latest.onmessage?.({ data: JSON.stringify({ type: "exited", exit_code: 130 }) });
    expect(onExit).toHaveBeenCalledWith(130);
  });

  it("接続前の入力・リサイズを保留し、入力は 64 KiB ごとの Binary、リサイズは JSON Text で送る", () => {
    const socket = connectPtySocket(config, "p1", { onOutput: vi.fn(), onExit: vi.fn() });
    socket.sendResize(120, 40);
    socket.sendInput("a".repeat(PTY_INPUT_CHUNK_BYTES + 10));
    expect(FakePtySocket.latest.sent).toHaveLength(0);

    FakePtySocket.latest.open();
    socket.sendInput(new Uint8Array([1, 2, 3]));
    const [resize, first, second, third] = FakePtySocket.latest.sent;
    expect(JSON.parse(resize as string)).toEqual({ type: "resize", cols: 120, rows: 40 });
    expect((first as Uint8Array).length).toBe(PTY_INPUT_CHUNK_BYTES);
    expect((second as Uint8Array).length).toBe(10);
    expect(Array.from(third as Uint8Array)).toEqual([1, 2, 3]);
  });

  it("close 後はハンドラを呼ばず送信もしない", () => {
    const onOutput = vi.fn();
    const onClose = vi.fn();
    const socket = connectPtySocket(config, "p1", { onOutput, onExit: vi.fn(), onClose });
    const fake = FakePtySocket.latest;
    socket.close();
    expect(fake.closed).toBe(true);
    expect(fake.onmessage).toBeNull();
    socket.sendInput("x");
    expect(fake.sent).toHaveLength(0);
    expect(onClose).not.toHaveBeenCalled();
  });

  it("破損 JSON・未知の制御・不正な exit_code・ArrayBuffer 以外の Binary を無視する", () => {
    const onOutput = vi.fn();
    const onExit = vi.fn();
    connectPtySocket(config, "p1", { onOutput, onExit });
    const fake = FakePtySocket.latest;
    for (const data of ["{broken", "null", "42", '"exited"', '{"type":"resized"}', '{"type":"exited","exit_code":"1"}']) {
      expect(() => fake.onmessage?.({ data })).not.toThrow();
    }
    fake.onmessage?.({ data: new Blob(["x"]) as unknown as ArrayBuffer });
    expect(onExit).not.toHaveBeenCalled();
    expect(onOutput).not.toHaveBeenCalled();

    fake.onmessage?.({ data: '{"type":"exited","exit_code":null}' });
    fake.onmessage?.({ data: '{"type":"exited"}' });
    expect(onExit.mock.calls).toEqual([[undefined], [undefined]]);
  });

  it("sendResize は非有限値を送らず、範囲外を 1..=65535 の整数へ丸める", () => {
    const socket = connectPtySocket(config, "p1", { onOutput: vi.fn(), onExit: vi.fn() });
    FakePtySocket.latest.open();
    socket.sendResize(Number.NaN, 24);
    socket.sendResize(80, Number.POSITIVE_INFINITY);
    socket.sendResize(0, -5);
    socket.sendResize(120.7, 1e9);
    expect(FakePtySocket.latest.sent.map((frame) => JSON.parse(frame as string))).toEqual([
      { type: "resize", cols: 1, rows: 1 },
      { type: "resize", cols: 120, rows: 65535 },
    ]);
  });

  it("切断後は送信を保留せず、再オープンされても古い入力を送らない", () => {
    const onClose = vi.fn();
    const socket = connectPtySocket(config, "p1", { onOutput: vi.fn(), onExit: vi.fn(), onClose });
    const fake = FakePtySocket.latest;
    fake.serverClose();
    expect(onClose).toHaveBeenCalledOnce();
    socket.sendInput("lost");
    socket.sendResize(80, 24);
    fake.onopen?.();
    expect(fake.sent).toHaveLength(0);
  });

  it("接続前の保留量が上限を超えたら古いフレームから破棄する", () => {
    const socket = connectPtySocket(config, "p1", { onOutput: vi.fn(), onExit: vi.fn() });
    const chunks = PTY_PENDING_MAX_BYTES / PTY_INPUT_CHUNK_BYTES + 2;
    for (let i = 0; i < chunks; i++) socket.sendInput(new Uint8Array(PTY_INPUT_CHUNK_BYTES).fill(i));
    FakePtySocket.latest.open();
    const sent = FakePtySocket.latest.sent as Uint8Array[];
    expect(sent.reduce((total, frame) => total + frame.length, 0)).toBeLessThanOrEqual(PTY_PENDING_MAX_BYTES);
    expect(sent.map((frame) => frame[0])).toEqual([2, 3, 4, 5]);
  });
});
