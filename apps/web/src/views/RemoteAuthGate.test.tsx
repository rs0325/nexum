import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import { jsonResponse } from "../test-support";
import RemoteAuthGate from "./RemoteAuthGate";

const bytes = (...values: number[]) => new Uint8Array(values).buffer;

function fakeCredential(response: Record<string, unknown>) {
  return {
    id: "cred-1",
    rawId: bytes(1, 2, 3),
    type: "public-key",
    authenticatorAttachment: "platform",
    getClientExtensionResults: () => ({}),
    response,
  };
}

type Routes = Record<string, (body: unknown) => Response>;

function stubAuthApi(routes: Routes) {
  const calls: { path: string; body: unknown }[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init?: RequestInit) => {
      const path = url.replace("/api/auth/", "");
      const body = init?.body ? JSON.parse(String(init.body)) : undefined;
      calls.push({ path, body });
      return routes[path](body);
    }),
  );
  return calls;
}

const credentials = { create: vi.fn(), get: vi.fn() };

describe("RemoteAuthGate", () => {
  beforeEach(() => {
    vi.stubGlobal("PublicKeyCredential", function PublicKeyCredential() {});
    Object.defineProperty(navigator, "credentials", { value: credentials, configurable: true });
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    credentials.create.mockReset();
    credentials.get.mockReset();
    delete (navigator as { credentials?: unknown }).credentials;
  });

  it("#pair= のトークンを 1 回だけ引き換え、端末名を付けて Passkey を登録し認証完了を通知する", async () => {
    const calls = stubAuthApi({
      status: () => jsonResponse({ authenticated: false, auth_mode: "unauthenticated", has_registered_passkeys: false }),
      "pairing/redeem": () =>
        jsonResponse({ pairing_id: "p1", registration_ticket: "ticket-1", ticket_expires_at_ms: 1, device_label_hint: "iPhone" }),
      "webauthn/register/start": () =>
        jsonResponse({
          challenge_id: "c1",
          public_key: {
            challenge: "AQID",
            rp: { id: "host.example.ts.net", name: "app" },
            user: { id: "BAUG", name: "u", displayName: "u" },
            pubKeyCredParams: [{ alg: -7, type: "public-key" }],
            excludeCredentials: [{ id: "Bwg", type: "public-key" }],
          },
        }),
      "webauthn/register/finish": () => jsonResponse({ authenticated: true, device: {} }),
    });
    credentials.create.mockResolvedValue(
      fakeCredential({
        clientDataJSON: bytes(9),
        attestationObject: bytes(10, 11),
        getTransports: () => ["internal"],
      }),
    );
    const onAuthenticated = vi.fn();
    render(
      <StrictMode>
        <RemoteAuthGate pairingToken="secret-token" revoked={false} onAuthenticated={onAuthenticated} />
      </StrictMode>,
    );

    const name = (await screen.findByLabelText("端末名")) as HTMLInputElement;
    expect(name.value).toBe("iPhone");
    expect(calls.filter((c) => c.path === "pairing/redeem")).toEqual([{ path: "pairing/redeem", body: { token: "secret-token" } }]);

    fireEvent.change(name, { target: { value: "My phone" } });
    fireEvent.click(screen.getByRole("button", { name: "Passkey を登録" }));
    await vi.waitFor(() => expect(onAuthenticated).toHaveBeenCalledTimes(1));

    expect(calls.find((c) => c.path === "webauthn/register/start")?.body).toEqual({
      registration_ticket: "ticket-1",
      device_name: "My phone",
    });
    const { publicKey } = credentials.create.mock.calls[0][0] as { publicKey: PublicKeyCredentialCreationOptions };
    expect(new Uint8Array(publicKey.challenge as ArrayBuffer)).toEqual(new Uint8Array([1, 2, 3]));
    expect(new Uint8Array(publicKey.user.id as ArrayBuffer)).toEqual(new Uint8Array([4, 5, 6]));
    expect(new Uint8Array(publicKey.excludeCredentials![0].id as ArrayBuffer)).toEqual(new Uint8Array([7, 8]));
    expect(calls.find((c) => c.path === "webauthn/register/finish")?.body).toEqual({
      challenge_id: "c1",
      device_name: "My phone",
      credential: {
        id: "cred-1",
        rawId: "AQID",
        type: "public-key",
        authenticatorAttachment: "platform",
        clientExtensionResults: {},
        response: { clientDataJSON: "CQ", attestationObject: "Cgs", transports: ["internal"] },
      },
    });
  });

  it("登録済み Passkey があればワンタップでログインする", async () => {
    const calls = stubAuthApi({
      status: () => jsonResponse({ authenticated: false, auth_mode: "unauthenticated", has_registered_passkeys: true }),
      "webauthn/login/start": () =>
        jsonResponse({ challenge_id: "c2", public_key: { challenge: "AQID", allowCredentials: [{ id: "AQID", type: "public-key" }] } }),
      "webauthn/login/finish": () => jsonResponse({ authenticated: true, device_id: "d1" }),
    });
    credentials.get.mockResolvedValue(
      fakeCredential({ clientDataJSON: bytes(1), authenticatorData: bytes(2), signature: bytes(3), userHandle: bytes(4) }),
    );
    const onAuthenticated = vi.fn();
    render(<RemoteAuthGate pairingToken={null} revoked onAuthenticated={onAuthenticated} />);

    expect(screen.getByRole("alert").textContent).toContain("この端末は失効されました");
    fireEvent.click(await screen.findByRole("button", { name: "Passkey でログイン" }));
    await vi.waitFor(() => expect(onAuthenticated).toHaveBeenCalledTimes(1));
    expect(calls.find((c) => c.path === "webauthn/login/finish")?.body).toMatchObject({
      challenge_id: "c2",
      credential: { rawId: "AQID", response: { clientDataJSON: "AQ", authenticatorData: "Ag", signature: "Aw", userHandle: "BA" } },
    });
  });

  it("期限切れトークン・クローン検知・取り消し・WebAuthn 非対応をそれぞれ分かりやすく表示する", async () => {
    stubAuthApi({
      status: () => jsonResponse({ authenticated: false, auth_mode: "unauthenticated", has_registered_passkeys: true }),
      "pairing/redeem": () => jsonResponse({ code: "pairing_expired_or_invalid", message: "expired" }, 401),
      "webauthn/login/start": () => jsonResponse({ challenge_id: "c3", public_key: { challenge: "AQID" } }),
      "webauthn/login/finish": () => jsonResponse({ code: "passkey_clone_detected", message: "sign count" }, 401),
    });
    credentials.get.mockResolvedValueOnce(
      fakeCredential({ clientDataJSON: bytes(1), authenticatorData: bytes(2), signature: bytes(3), userHandle: null }),
    );
    const { unmount } = render(<RemoteAuthGate pairingToken={null} revoked={false} onAuthenticated={vi.fn()} />);

    fireEvent.change(screen.getByLabelText("ペアリングトークン"), { target: { value: "old" } });
    fireEvent.click(screen.getByRole("button", { name: "ペアリング" }));
    expect((await screen.findByRole("alert")).textContent).toContain("ペアリングトークンが期限切れか無効です");

    fireEvent.click(await screen.findByRole("button", { name: "Passkey でログイン" }));
    await vi.waitFor(() => expect(screen.getByRole("alert").textContent).toContain("Passkey の複製が検知されたため拒否しました"));

    credentials.get.mockRejectedValueOnce(new DOMException("cancel", "NotAllowedError"));
    fireEvent.click(screen.getByRole("button", { name: "Passkey でログイン" }));
    await vi.waitFor(() => expect(screen.getByRole("alert").textContent).toContain("操作が取り消されたか"));
    unmount();

    vi.stubGlobal("PublicKeyCredential", undefined);
    render(<RemoteAuthGate pairingToken={null} revoked={false} onAuthenticated={vi.fn()} />);
    await act(async () => {});
    expect(screen.getByRole("alert").textContent).toContain("Passkey (WebAuthn) に対応していない");
    expect((screen.getByRole("button", { name: "Passkey でログイン" }) as HTMLButtonElement).disabled).toBe(true);
  });
});
