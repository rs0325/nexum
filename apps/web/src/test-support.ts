import type { WsServerEnvelope } from "@nexum/rpc-types";

/** テスト用の最小 WebSocket。生成されたインスタンスを `instances` に記録する。 */
export class FakeWebSocket {
  static instances: FakeWebSocket[] = [];
  onmessage: ((event: { data: string }) => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  closed = false;

  constructor(readonly url: string) {
    FakeWebSocket.instances.push(this);
  }

  static get latest(): FakeWebSocket {
    return FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  }

  emit(envelope: WsServerEnvelope): void {
    this.onmessage?.({ data: JSON.stringify(envelope) });
  }

  /** サーバー側からの切断。`code` 省略時は異常切断（`1006`）。 */
  serverClose(code = 1006): void {
    this.onclose?.({ code });
  }

  close(): void {
    this.closed = true;
  }
}

export function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
}
