import type { PasskeyDeviceRecord, PushWebhookRecord, RemoteAccessStatusResult } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { mountPanel, settle } from "../panels/remoteTestSupport";
import RemoteSettingsModal from "./RemoteSettingsModal";

const loopbackStatus: RemoteAccessStatusResult = {
  auth_mode: "loopback_token",
  active_device_count: 1,
  recommended_tailscale_command: "tailscale serve --bg http://127.0.0.1:47820",
  detected_rp_origins: ["https://host.example.ts.net"],
};

function device(id: string): PasskeyDeviceRecord {
  return {
    device_id: id,
    device_name: `phone-${id}`,
    rp_id: "host.example.ts.net",
    aaguid: "",
    transports: [],
    created_at_ms: 1,
    active_session_count: 1,
  };
}

const webhook: PushWebhookRecord = {
  webhook_id: "wh1",
  kind: "discord",
  name: "team",
  masked_url: "https://discord.com/api/webhooks/…cdef",
  enabled: true,
  enabled_kinds: [],
  created_at_ms: 1,
  updated_at_ms: 1,
};

function handlers(overrides: Record<string, (params: unknown) => unknown> = {}) {
  return {
    "remote_access.status": () => loopbackStatus,
    "remote_access.device.list": () => ({ devices: [device("d1")], current_device_id: undefined }),
    "push.subscription.list": () => ({ subscriptions: [] }),
    "push.webhook.list": () => ({ webhooks: [] }),
    ...overrides,
  };
}

function setNavigator(key: string, value: unknown) {
  Object.defineProperty(navigator, key, { value, configurable: true });
}

describe("RemoteSettingsModal", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    delete (navigator as { serviceWorker?: unknown }).serviceWorker;
    delete (navigator as { userAgent?: unknown }).userAgent;
  });

  it("Tailscale 案内をコピーでき、60 秒 QR を img の data URI で XSS 安全に描画してカウントダウン後に期限切れにする", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    vi.setSystemTime(1_000_000);
    const writeText = vi.fn(async () => {});
    setNavigator("clipboard", { writeText });
    const { callsOf } = await mountPanel(
      handlers({
        "remote_access.pairing.start": () => ({
          pairing_id: "p1",
          pairing_url: "https://host.example.ts.net/#pair=tok",
          qr_svg: '<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>',
          expires_at_ms: 1_060_000,
          ttl_secs: 60,
        }),
      }),
      <RemoteSettingsModal onClose={() => {}} />,
    );

    expect(screen.getByText("tailscale serve --bg http://127.0.0.1:47820")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "コピー" }));
    expect(writeText).toHaveBeenCalledWith("tailscale serve --bg http://127.0.0.1:47820");

    fireEvent.click(screen.getByRole("button", { name: "QR を生成" }));
    const qr = (await screen.findByAltText("ペアリング用 QR コード")) as HTMLImageElement;
    // act 外の応答で描画された QR の useEffect（setInterval 登録）を、時刻を進める前に確実に実行させる。
    await act(async () => {});
    expect(callsOf("remote_access.pairing.start")).toEqual([{ rp_origin: "https://host.example.ts.net" }]);
    expect(qr.src.startsWith("data:image/svg+xml;charset=utf-8,")).toBe(true);
    expect(document.querySelector("script")).toBeNull();
    expect(screen.getByRole("timer").textContent).toBe("残り 60 秒");

    act(() => vi.advanceTimersByTime(30_000));
    expect(screen.getByRole("timer").textContent).toBe("残り 30 秒");
    act(() => vi.advanceTimersByTime(30_000));
    expect(screen.getByText("QR の有効期限が切れました。再生成してください。")).toBeTruthy();
    expect(screen.queryByAltText("ペアリング用 QR コード")).toBeNull();
    delete (navigator as { clipboard?: unknown }).clipboard;
  });

  it("遠隔セッションでは QR ペアリングを Loopback 専用として案内し、端末をワンクリックで失効する", async () => {
    vi.spyOn(window, "confirm").mockReturnValue(true);
    const { callsOf, store } = await mountPanel(
      handlers({
        "remote_access.status": () => ({ ...loopbackStatus, auth_mode: "remote_passkey" }),
        "remote_access.device.list": () => ({ devices: [device("d1"), device("d2")], current_device_id: "d2" }),
        "remote_access.device.revoke": () => ({ revoked: true, disconnected_sessions: 1 }),
      }),
      <RemoteSettingsModal onClose={() => {}} />,
    );

    expect(screen.getByText("QR ペアリングはこのマシン上のローカル接続からだけ生成できます。")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "QR を生成" })).toBeNull();
    expect(screen.getByText("この端末")).toBeTruthy();

    const row = screen.getByText("phone-d1").closest("li")!;
    fireEvent.click(within(row as HTMLElement).getByRole("button", { name: "失効" }));
    await settle();
    expect(callsOf("remote_access.device.revoke")).toEqual([{ device_id: "d1" }]);
    expect(screen.queryByText("phone-d1")).toBeNull();
    expect(store.getState().remoteDevices.map((d) => d.device_id)).toEqual(["d2"]);
  });

  it("VAPID 公開鍵で pushManager を購読して登録し、テスト送信の結果を表示する", async () => {
    const subscribe = vi.fn(async () => ({
      endpoint: "https://push.example/ep1",
      toJSON: () => ({ endpoint: "https://push.example/ep1", keys: { p256dh: "BPk", auth: "QUE" } }),
    }));
    const registration = { pushManager: { getSubscription: vi.fn(async () => null), subscribe } };
    setNavigator("serviceWorker", { ready: Promise.resolve(registration) });
    vi.stubGlobal("PushManager", function PushManager() {});
    vi.stubGlobal("Notification", { requestPermission: vi.fn(async () => "granted") });
    const record = {
      subscription_id: "ps1",
      endpoint_masked: "push.example/…ep1",
      enabled_kinds: [],
      created_at_ms: 1,
      updated_at_ms: 1,
      consecutive_failures: 0,
    };
    const { callsOf } = await mountPanel(
      handlers({
        "push.vapid.public_key": () => ({ public_key_b64url: "AQID" }),
        "push.subscribe": () => record,
        "push.test": () => ({ delivered: 1, removed_gone: 0, failures: [] }),
      }),
      <RemoteSettingsModal onClose={() => {}} />,
    );

    expect(screen.queryByText("iPhone / iPad で通知を受け取るには")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "この端末で通知を受け取る" }));
    await screen.findByText("push.example/…ep1");
    const options = (subscribe.mock.calls[0] as unknown as [PushSubscriptionOptionsInit])[0];
    expect(options.userVisibleOnly).toBe(true);
    expect(new Uint8Array(options.applicationServerKey as ArrayBuffer)).toEqual(new Uint8Array([1, 2, 3]));
    expect(callsOf("push.subscribe")).toEqual([{ endpoint: "https://push.example/ep1", p256dh_b64url: "BPk", auth_b64url: "QUE" }]);

    await waitFor(() => {
      expect((screen.getByRole("button", { name: "テスト送信" }) as HTMLButtonElement).disabled).toBe(false);
    });
    fireEvent.click(screen.getByRole("button", { name: "テスト送信" }));
    expect((await screen.findByText(/配信 1 件/)).textContent).toContain("無効購読の削除 0 件");
    expect(callsOf("push.test")).toEqual([{ subscription_id: "ps1" }]);
  });

  it("ホーム画面未追加の iOS Safari ではホーム画面追加ガイドを表示する", async () => {
    setNavigator("userAgent", "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Safari/604.1");
    await mountPanel(handlers(), <RemoteSettingsModal onClose={() => {}} />);
    expect(screen.getByText("iPhone / iPad で通知を受け取るには")).toBeTruthy();
    expect(screen.getByText(/ホーム画面に追加/)).toBeTruthy();
  });

  it("Webhook を追加するとマスク済み URL だけを表示し、生 URL・トークンを入力欄とストアに残さない", async () => {
    const { callsOf, store } = await mountPanel(
      handlers({ "push.webhook.upsert": () => webhook }),
      <RemoteSettingsModal onClose={() => {}} />,
    );
    const rawUrl = "https://discord.com/api/webhooks/123/secret-abcdef";
    fireEvent.change(screen.getByLabelText("名前"), { target: { value: "team" } });
    fireEvent.change(screen.getByLabelText("URL"), { target: { value: rawUrl } });
    fireEvent.change(screen.getByLabelText(/Bearer トークン/), { target: { value: "bearer-secret" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await screen.findByText("https://discord.com/api/webhooks/…cdef");
    expect(callsOf("push.webhook.upsert")).toEqual([
      {
        kind: "discord",
        name: "team",
        url: rawUrl,
        bearer_token: "bearer-secret",
        enabled: true,
        enabled_kinds: ["tool_approval", "clarification_question", "lease_conflict", "secret_input", "stage_or_budget_gate"],
      },
    ]);
    expect((screen.getByLabelText("URL") as HTMLInputElement).value).toBe("");
    expect((screen.getByLabelText(/Bearer トークン/) as HTMLInputElement).value).toBe("");
    expect(document.body.innerHTML).not.toContain("secret-abcdef");
    expect(JSON.stringify(store.getState())).not.toContain("bearer-secret");
  });

  it("Webhook の保存に失敗しても生 URL・トークンを入力欄に残さない", async () => {
    await mountPanel(
      handlers({
        "push.webhook.upsert": () => {
          throw new Error("ssrf blocked");
        },
      }),
      <RemoteSettingsModal onClose={() => {}} />,
    );
    fireEvent.change(screen.getByLabelText("名前"), { target: { value: "team" } });
    fireEvent.change(screen.getByLabelText("URL"), { target: { value: "https://hooks.example/secret-path" } });
    fireEvent.change(screen.getByLabelText(/Bearer トークン/), { target: { value: "bearer-secret" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await screen.findByText(/ssrf blocked/);
    expect((screen.getByLabelText("URL") as HTMLInputElement).value).toBe("");
    expect((screen.getByLabelText(/Bearer トークン/) as HTMLInputElement).value).toBe("");
    expect((screen.getByLabelText("名前") as HTMLInputElement).value).toBe("team");
  });

  it("再確認ボタンで remote_access.status を再取得し、コマンドと公開 Origin 選択状態を同期できる", async () => {
    let statusCalls = 0;
    const { callsOf } = await mountPanel(
      handlers({
        "remote_access.status": () => {
          statusCalls += 1;
          if (statusCalls === 1) {
            return {
              ...loopbackStatus,
              recommended_tailscale_command: "tailscale serve --bg --https=8443 http://127.0.0.1:47820",
              detected_rp_origins: [],
            };
          }
          return {
            ...loopbackStatus,
            recommended_tailscale_command: "tailscale serve --bg --https=8443 http://127.0.0.1:47820",
            detected_rp_origins: ["https://host.example.ts.net:8443"],
          };
        },
        "remote_access.pairing.start": () => ({
          pairing_id: "p2",
          pairing_url: "https://host.example.ts.net:8443/#pair=tok2",
          qr_svg: '<svg xmlns="http://www.w3.org/2000/svg"></svg>',
          expires_at_ms: Date.now() + 60_000,
          ttl_secs: 60,
        }),
      }),
      <RemoteSettingsModal onClose={() => {}} />,
    );

    expect(screen.getByText(/公開 Origin が検出されていません/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "QR を生成" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "再確認" }));
    const select = (await screen.findByLabelText("公開 Origin")) as HTMLSelectElement;
    expect(select.value).toBe("https://host.example.ts.net:8443");

    fireEvent.click(screen.getByRole("button", { name: "QR を生成" }));
    await screen.findByAltText("ペアリング用 QR コード");
    expect(callsOf("remote_access.pairing.start")).toEqual([{ rp_origin: "https://host.example.ts.net:8443" }]);
  });
});
