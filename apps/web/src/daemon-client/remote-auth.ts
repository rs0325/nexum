// 遠隔認証画面・遠隔設定画面だけが読み込む遅延モジュール。初期バンドルから import しないこと。
import type {
  ErrorCode,
  JsonValue,
  PairingRedeemRequest,
  PairingRedeemResponse,
  PushSubscribeParams,
  RemoteAuthLogoutResponse,
  RemoteAuthStatusResponse,
  WebAuthnLoginFinishRequest,
  WebAuthnLoginFinishResponse,
  WebAuthnLoginStartResponse,
  WebAuthnRegisterFinishRequest,
  WebAuthnRegisterFinishResponse,
  WebAuthnRegisterStartRequest,
  WebAuthnRegisterStartResponse,
} from "@nexum/rpc-types";
import { DaemonRpcError } from "./http";

/**
 * 同一オリジンの `/api/auth/*` を Cookie 付きで呼び出す。`body` 省略時は `GET`、指定時は JSON の `POST`。
 *
 * エラー応答の本文が `{ code, message }` ならその `code` を持つ `DaemonRpcError`、
 * 読めなければ HTTP ステータスを本文にした `Error` を投げる。
 */
async function authRequest<T>(path: string, body?: unknown): Promise<T> {
  const res = await fetch(`/api/auth/${path}`, {
    method: body === undefined ? "GET" : "POST",
    credentials: "same-origin",
    headers: body === undefined ? undefined : { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const payload = (await res.json().catch(() => null)) as { code?: ErrorCode; message?: string } | null;
  if (!res.ok) {
    if (typeof payload?.code === "string") {
      throw new DaemonRpcError({ code: payload.code, message: payload.message ?? `HTTP ${res.status}` });
    }
    throw new Error(`HTTP ${res.status}`);
  }
  return payload as T;
}

export const remoteAuthApi = {
  status: () => authRequest<RemoteAuthStatusResponse>("status"),
  redeemPairing: (req: PairingRedeemRequest) => authRequest<PairingRedeemResponse>("pairing/redeem", req),
  registerStart: (req: WebAuthnRegisterStartRequest) =>
    authRequest<WebAuthnRegisterStartResponse>("webauthn/register/start", req),
  registerFinish: (req: WebAuthnRegisterFinishRequest) =>
    authRequest<WebAuthnRegisterFinishResponse>("webauthn/register/finish", req),
  loginStart: () => authRequest<WebAuthnLoginStartResponse>("webauthn/login/start", {}),
  loginFinish: (req: WebAuthnLoginFinishRequest) =>
    authRequest<WebAuthnLoginFinishResponse>("webauthn/login/finish", req),
  logout: () => authRequest<RemoteAuthLogoutResponse>("logout", {}),
};

export function base64UrlToBytes(value: string): Uint8Array<ArrayBuffer> {
  const base64 = value.replace(/-/g, "+").replace(/_/g, "/").padEnd(Math.ceil(value.length / 4) * 4, "=");
  return Uint8Array.from(atob(base64), (c) => c.charCodeAt(0));
}

export function bytesToBase64Url(buffer: ArrayBuffer): string {
  let binary = "";
  for (const byte of new Uint8Array(buffer)) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/** ブラウザが WebAuthn（Passkey）を利用できるか。非セキュアコンテキストでは利用できない。 */
export function isWebAuthnSupported(): boolean {
  return typeof window.PublicKeyCredential === "function" && typeof navigator.credentials?.create === "function";
}

type CredentialDescriptorJson = { id: string; type: PublicKeyCredentialType; transports?: AuthenticatorTransport[] };

function toDescriptors(list: CredentialDescriptorJson[] | undefined): PublicKeyCredentialDescriptor[] | undefined {
  return list?.map((c) => ({ ...c, id: base64UrlToBytes(c.id) }));
}

/**
 * `PublicKeyCredentialCreationOptionsJSON` で Passkey を作成し、`RegistrationResponseJSON` を返す。
 *
 * ブラウザが資格情報を返さなければ `NotAllowedError` の `DOMException` を投げる。
 */
export async function createPasskey(options: JsonValue): Promise<JsonValue> {
  const json = options as unknown as PublicKeyCredentialCreationOptions & {
    challenge: string;
    user: PublicKeyCredentialUserEntity & { id: string };
    excludeCredentials?: CredentialDescriptorJson[];
  };
  const credential = (await navigator.credentials.create({
    publicKey: {
      ...json,
      challenge: base64UrlToBytes(json.challenge),
      user: { ...json.user, id: base64UrlToBytes(json.user.id) },
      excludeCredentials: toDescriptors(json.excludeCredentials),
    },
  })) as PublicKeyCredential | null;
  if (!credential) throw new DOMException("passkey creation returned no credential", "NotAllowedError");
  const response = credential.response as AuthenticatorAttestationResponse;
  return {
    id: credential.id,
    rawId: bytesToBase64Url(credential.rawId),
    type: credential.type,
    authenticatorAttachment: credential.authenticatorAttachment,
    clientExtensionResults: credential.getClientExtensionResults() as JsonValue,
    response: {
      clientDataJSON: bytesToBase64Url(response.clientDataJSON),
      attestationObject: bytesToBase64Url(response.attestationObject),
      transports: response.getTransports?.() ?? [],
    },
  };
}

/**
 * `PublicKeyCredentialRequestOptionsJSON` で Passkey 認証し、`AuthenticationResponseJSON` を返す。
 *
 * ブラウザが資格情報を返さなければ `NotAllowedError` の `DOMException` を投げる。
 */
export async function getPasskey(options: JsonValue): Promise<JsonValue> {
  const json = options as unknown as PublicKeyCredentialRequestOptions & {
    challenge: string;
    allowCredentials?: CredentialDescriptorJson[];
  };
  const credential = (await navigator.credentials.get({
    publicKey: {
      ...json,
      challenge: base64UrlToBytes(json.challenge),
      allowCredentials: toDescriptors(json.allowCredentials),
    },
  })) as PublicKeyCredential | null;
  if (!credential) throw new DOMException("passkey assertion returned no credential", "NotAllowedError");
  const response = credential.response as AuthenticatorAssertionResponse;
  return {
    id: credential.id,
    rawId: bytesToBase64Url(credential.rawId),
    type: credential.type,
    authenticatorAttachment: credential.authenticatorAttachment,
    clientExtensionResults: credential.getClientExtensionResults() as JsonValue,
    response: {
      clientDataJSON: bytesToBase64Url(response.clientDataJSON),
      authenticatorData: bytesToBase64Url(response.authenticatorData),
      signature: bytesToBase64Url(response.signature),
      userHandle: response.userHandle ? bytesToBase64Url(response.userHandle) : null,
    },
  };
}

export function isPushSupported(): boolean {
  return "serviceWorker" in navigator && "PushManager" in window && "Notification" in window;
}

/** ホーム画面に追加していない iOS / iPadOS の Safari。Web Push はホーム画面のアプリからだけ使える。 */
export function needsIosHomeScreen(): boolean {
  const ios = /iPad|iPhone|iPod/.test(navigator.userAgent) || (navigator.userAgent.includes("Macintosh") && navigator.maxTouchPoints > 1);
  const standalone =
    (navigator as Navigator & { standalone?: boolean }).standalone === true ||
    window.matchMedia?.("(display-mode: standalone)").matches === true;
  return ios && !standalone;
}

function toBase64Url(value: string): string {
  return value.replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/** 購読の公開鍵を無パディング base64url で返す。`getKey()` が使えなければ `toJSON().keys` を正規化する。 */
function subscriptionKey(subscription: PushSubscription, name: PushEncryptionKeyName): string {
  const raw = subscription.getKey?.(name);
  const key = raw ? bytesToBase64Url(raw) : toBase64Url(subscription.toJSON().keys?.[name] ?? "");
  if (!key) throw new Error(`push subscription has no ${name} key`);
  return key;
}

/**
 * 通知許可を求めて Service Worker の `pushManager` で購読し、`push.subscribe` の引数を返す。
 *
 * 既存の購読が同じ VAPID 公開鍵ならそれを使い、異なれば解除して購読し直す。
 * 許可されなければ `NotAllowedError` の `DOMException`、エンドポイントや鍵が欠けていれば `Error` を投げる。
 */
export async function subscribeBrowserPush(vapidPublicKey: string): Promise<PushSubscribeParams> {
  if ((await Notification.requestPermission()) !== "granted") {
    throw new DOMException("notification permission denied", "NotAllowedError");
  }
  const registration = await navigator.serviceWorker.ready;
  const applicationServerKey = base64UrlToBytes(vapidPublicKey);
  let subscription = await registration.pushManager.getSubscription();
  const currentKey = subscription?.options?.applicationServerKey;
  if (subscription && (!currentKey || bytesToBase64Url(currentKey) !== bytesToBase64Url(applicationServerKey.buffer))) {
    await subscription.unsubscribe();
    subscription = null;
  }
  subscription ??= await registration.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey });
  if (!subscription.endpoint) throw new Error("push subscription has no endpoint");
  return {
    endpoint: subscription.endpoint,
    p256dh_b64url: subscriptionKey(subscription, "p256dh"),
    auth_b64url: subscriptionKey(subscription, "auth"),
  };
}

/** このブラウザの購読を解除し、解除したエンドポイントを返す。購読が無ければ `null`。 */
export async function unsubscribeBrowserPush(): Promise<string | null> {
  const registration = await navigator.serviceWorker.ready;
  const subscription = await registration.pushManager.getSubscription();
  if (!subscription) return null;
  await subscription.unsubscribe();
  return subscription.endpoint;
}
