import type {
  AttentionKind,
  PushTestResult,
  PushWebhookRecord,
  RemoteAccessStatusResult,
  RemotePairingStartResult,
  WebhookKind,
} from "@nexum/rpc-types";
import { useEffect, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useAction } from "../components/useAction";
import { useCore, useCoreState } from "../core-store";
import {
  isPushSupported,
  needsIosHomeScreen,
  subscribeBrowserPush,
  unsubscribeBrowserPush,
} from "../daemon-client/remote-auth";
import { formatTime, useNow } from "../panels/remoteShared";
import { FailureNotice, Modal, Section } from "./RemotePwaShared";

const ALL_KINDS: AttentionKind[] = [
  "tool_approval",
  "clarification_question",
  "lease_conflict",
  "secret_input",
  "stage_or_budget_gate",
];
const WEBHOOK_KINDS: WebhookKind[] = ["discord", "slack", "ntfy"];

function AccessStatus({
  status,
  onRefresh,
  refreshing,
}: {
  status: RemoteAccessStatusResult;
  onRefresh: () => void;
  refreshing: boolean;
}) {
  const { t } = useTranslation();
  const copy = useAction();
  return (
    <Section title={t("remoteSettings.statusTitle")}>
      <p>
        {t("remoteSettings.authMode")}: <strong>{t(`remoteSettings.mode.${status.auth_mode}`)}</strong>
        {" · "}
        {t("remoteSettings.activeDevices", { count: status.active_device_count })}
      </p>
      <p className="muted">{t("remoteSettings.tailscaleHint")}</p>
      <div className="rpwa-command">
        <code className="mono">{status.recommended_tailscale_command}</code>
        <button
          type="button"
          className="button"
          onClick={() => void copy.run(() => navigator.clipboard.writeText(status.recommended_tailscale_command))}
        >
          {t("remoteSettings.copy")}
        </button>
        <button type="button" className="button" disabled={refreshing} onClick={onRefresh}>
          {t("workspaceMissing.recheckAction")}
        </button>
      </div>
      {copy.failure !== null && <FailureNotice failure={copy.failure} />}
    </Section>
  );
}

/** 表示中だけ 1 秒ごとに残り秒数を更新する QR。期限切れで `onExpired` を呼ぶ。 */
function PairingQr({ pairing, onExpired }: { pairing: RemotePairingStartResult; onExpired: () => void }) {
  const { t } = useTranslation();
  const now = useNow();
  const remaining = Math.max(0, Math.ceil((pairing.expires_at_ms - now) / 1000));
  useEffect(() => {
    if (remaining === 0) onExpired();
  }, [remaining]);
  if (remaining === 0) return null;
  return (
    <div className="rpwa-qr">
      <img alt={t("remoteSettings.qrAlt")} src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(pairing.qr_svg)}`} />
      <p role="timer">{t("remoteSettings.expiresIn", { seconds: remaining })}</p>
    </div>
  );
}

/** 60 秒有効の QR ペアリング。QR の SVG は `<img>` の data URI として描画し、スクリプトを実行させない。 */
function Pairing({ status }: { status: RemoteAccessStatusResult }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [origin, setOrigin] = useState(status.detected_rp_origins[0] ?? "");
  const [pairing, setPairing] = useState<RemotePairingStartResult | null>(null);
  const [expired, setExpired] = useState(false);
  const action = useAction();
  useEffect(() => {
    if (!status.detected_rp_origins.includes(origin)) {
      setOrigin(status.detected_rp_origins[0] ?? "");
    }
  }, [status.detected_rp_origins, origin]);
  if (status.auth_mode !== "loopback_token") {
    return (
      <Section title={t("remoteSettings.pairingTitle")}>
        <p className="muted">{t("remoteSettings.pairingLoopbackOnly")}</p>
      </Section>
    );
  }
  const generate = () =>
    action.run(async () => {
      const result = await store.startPairing(origin);
      setExpired(false);
      setPairing(result);
    });
  return (
    <Section title={t("remoteSettings.pairingTitle")}>
      {status.detected_rp_origins.length === 0 ? (
        <p className="muted">{t("remoteSettings.noOrigins")}</p>
      ) : (
        <div className="rpwa-row">
          <select aria-label={t("remoteSettings.rpOrigin")} value={origin} onChange={(e) => setOrigin(e.target.value)}>
            {status.detected_rp_origins.map((o) => (
              <option key={o} value={o}>
                {o}
              </option>
            ))}
          </select>
          <button
            type="button"
            className="button primary"
            disabled={action.pending || !origin}
            onClick={() => void generate()}
          >
            {t("remoteSettings.generateQr")}
          </button>
        </div>
      )}
      {pairing && !expired && <PairingQr key={pairing.expires_at_ms} pairing={pairing} onExpired={() => setExpired(true)} />}
      {pairing && expired && <p className="muted">{t("remoteSettings.qrExpired")}</p>}
      {action.failure !== null && <FailureNotice failure={action.failure} />}
    </Section>
  );
}

function Devices() {
  const { t } = useTranslation();
  const { store } = useCore();
  const devices = useCoreState((s) => s.remoteDevices);
  const currentDeviceId = useCoreState((s) => s.currentDeviceId);
  const action = useAction();
  const revoke = (deviceId: string, name: string) => {
    if (window.confirm(t("remoteSettings.revokeConfirm", { name }))) {
      void action.run(() => store.revokeRemoteDevice(deviceId));
    }
  };
  return (
    <Section title={t("remoteSettings.devicesTitle")}>
      {devices.length === 0 ? (
        <p className="muted">{t("remoteSettings.noDevices")}</p>
      ) : (
        <ul className="rpwa-list">
          {devices.map((device) => (
            <li key={device.device_id}>
              <div>
                <strong>{device.device_name}</strong>
                {device.device_id === currentDeviceId && <span className="tag">{t("remoteSettings.thisDevice")}</span>}
                <p className="muted">
                  {t("remoteSettings.lastUsed", { time: formatTime(device.last_used_at_ms ?? device.created_at_ms) })}
                </p>
              </div>
              <button
                type="button"
                className="button danger"
                disabled={action.pending}
                onClick={() => revoke(device.device_id, device.device_name)}
              >
                {t("remoteSettings.revoke")}
              </button>
            </li>
          ))}
        </ul>
      )}
      {action.failure !== null && <FailureNotice failure={action.failure} />}
    </Section>
  );
}

function TestResult({ result }: { result: PushTestResult | null }) {
  const { t } = useTranslation();
  if (!result) return null;
  return (
    <p role="status" className="muted">
      {t("push.testResult", { delivered: result.delivered, removed: result.removed_gone })}
      {result.failures.length > 0 && ` · ${result.failures.join(", ")}`}
    </p>
  );
}

function PushSettings() {
  const { t } = useTranslation();
  const { store } = useCore();
  const subscriptions = useCoreState((s) => s.pushSubscriptions);
  const [testResult, setTestResult] = useState<PushTestResult | null>(null);
  const action = useAction();
  const supported = isPushSupported();
  const subscribe = () =>
    action.run(async () => {
      const { public_key_b64url } = await store.pushVapidPublicKey();
      await store.subscribePush(await subscribeBrowserPush(public_key_b64url));
    });
  const unsubscribeThis = () =>
    action.run(async () => {
      const endpoint = await unsubscribeBrowserPush();
      if (endpoint) await store.unsubscribePush({ endpoint });
    });
  return (
    <Section title={t("push.title")}>
      {needsIosHomeScreen() && (
        <div className="notice" data-tone="attention" data-ios-guide="">
          <h2>{t("push.iosGuideTitle")}</h2>
          <p>{t("push.iosGuideBody")}</p>
        </div>
      )}
      {supported ? (
        <div className="rpwa-row">
          <button type="button" className="button primary" disabled={action.pending} onClick={() => void subscribe()}>
            {t("push.subscribe")}
          </button>
          <button type="button" className="button" disabled={action.pending} onClick={() => void unsubscribeThis()}>
            {t("push.unsubscribeThis")}
          </button>
        </div>
      ) : (
        <p className="muted">{t("push.unsupported")}</p>
      )}
      {subscriptions.length === 0 ? (
        <p className="muted">{t("push.noSubscriptions")}</p>
      ) : (
        <ul className="rpwa-list">
          {subscriptions.map((sub) => (
            <li key={sub.subscription_id}>
              <div>
                <span className="mono">{sub.endpoint_masked}</span>
                {sub.last_failure_reason && <p className="muted">{sub.last_failure_reason}</p>}
              </div>
              <span className="rpwa-row">
                <button
                  type="button"
                  className="button"
                  disabled={action.pending}
                  onClick={() =>
                    void action.run(async () => setTestResult(await store.testPush({ subscription_id: sub.subscription_id })))
                  }
                >
                  {t("push.test")}
                </button>
                <button
                  type="button"
                  className="button danger"
                  aria-label={t("push.remove", { endpoint: sub.endpoint_masked })}
                  disabled={action.pending}
                  onClick={() => void action.run(() => store.unsubscribePush({ subscription_id: sub.subscription_id }))}
                >
                  <Icon name="trash" />
                </button>
              </span>
            </li>
          ))}
        </ul>
      )}
      <TestResult result={testResult} />
      {action.failure !== null && <FailureNotice failure={action.failure} />}
    </Section>
  );
}

/** 補助 Webhook。デーモンはマスク済み URL だけを返し、入力した生 URL・トークンは保存後に入力欄から消す。 */
function Webhooks() {
  const { t } = useTranslation();
  const { store } = useCore();
  const [webhooks, setWebhooks] = useState<PushWebhookRecord[]>([]);
  const [kind, setKind] = useState<WebhookKind>("discord");
  const [name, setName] = useState("");
  const [url, setUrl] = useState("");
  const [bearer, setBearer] = useState("");
  const [testResult, setTestResult] = useState<PushTestResult | null>(null);
  const action = useAction();

  useEffect(() => {
    void action.run(async () => setWebhooks((await store.listWebhooks()).webhooks));
    // 初回表示時だけ取得する。
  }, [store]);

  const replace = (record: PushWebhookRecord) =>
    setWebhooks((list) =>
      list.some((w) => w.webhook_id === record.webhook_id)
        ? list.map((w) => (w.webhook_id === record.webhook_id ? record : w))
        : [...list, record],
    );

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!name.trim() || !url.trim()) return;
    const request = {
      kind,
      name: name.trim(),
      url: url.trim(),
      ...(bearer ? { bearer_token: bearer } : {}),
      enabled: true,
      enabled_kinds: ALL_KINDS,
    };
    // 生 URL・トークンは失敗時も入力欄に残さない。
    setUrl("");
    setBearer("");
    void action.run(async () => {
      replace(await store.upsertWebhook(request));
      setName("");
    });
  };

  const changeKind = (next: WebhookKind) => {
    setKind(next);
    setUrl("");
    setBearer("");
  };

  const toggle = (w: PushWebhookRecord) =>
    action.run(async () =>
      replace(
        await store.upsertWebhook({
          webhook_id: w.webhook_id,
          kind: w.kind,
          name: w.name,
          enabled: !w.enabled,
          enabled_kinds: w.enabled_kinds,
        }),
      ),
    );

  const remove = (w: PushWebhookRecord) => {
    if (!window.confirm(t("push.webhookDeleteConfirm", { name: w.name }))) return;
    void action.run(async () => {
      await store.deleteWebhook(w.webhook_id);
      setWebhooks((list) => list.filter((x) => x.webhook_id !== w.webhook_id));
    });
  };

  return (
    <Section title={t("push.webhooksTitle")}>
      <ul className="rpwa-list">
        {webhooks.map((w) => (
          <li key={w.webhook_id}>
            <div>
              <strong>{w.name}</strong> <span className="tag">{t(`push.webhookKinds.${w.kind}`)}</span>
              <p className="mono muted">{w.masked_url}</p>
            </div>
            <span className="rpwa-row">
              <label className="rpwa-check">
                <input type="checkbox" checked={w.enabled} disabled={action.pending} onChange={() => void toggle(w)} />
                {t("push.enabled")}
              </label>
              <button
                type="button"
                className="button"
                disabled={action.pending}
                onClick={() => void action.run(async () => setTestResult(await store.testPush({ webhook_id: w.webhook_id })))}
              >
                {t("push.test")}
              </button>
              <button
                type="button"
                className="button danger"
                aria-label={t("push.webhookDelete", { name: w.name })}
                disabled={action.pending}
                onClick={() => remove(w)}
              >
                <Icon name="trash" />
              </button>
            </span>
          </li>
        ))}
      </ul>
      <form className="rpwa-form" onSubmit={submit}>
        <label>
          <span>{t("push.webhookKind")}</span>
          <select value={kind} onChange={(e) => changeKind(e.target.value as WebhookKind)}>
            {WEBHOOK_KINDS.map((k) => (
              <option key={k} value={k}>
                {t(`push.webhookKinds.${k}`)}
              </option>
            ))}
          </select>
        </label>
        <label>
          <span>{t("push.webhookName")}</span>
          <input required value={name} onChange={(e) => setName(e.target.value)} />
        </label>
        <label>
          <span>{t("push.webhookUrl")}</span>
          <input
            required
            type="url"
            className="mono"
            autoComplete="off"
            placeholder="https://"
            value={url}
            onChange={(e) => setUrl(e.target.value)}
          />
        </label>
        <label>
          <span>
            {t("push.webhookToken")} <span className="muted">({t("common.optional")})</span>
          </span>
          <input type="password" autoComplete="off" value={bearer} onChange={(e) => setBearer(e.target.value)} />
        </label>
        <button type="submit" className="button primary" disabled={action.pending || !name.trim() || !url.trim()}>
          {t("push.webhookSave")}
        </button>
      </form>
      <TestResult result={testResult} />
      {action.failure !== null && <FailureNotice failure={action.failure} />}
    </Section>
  );
}

/** 遠隔アクセス状態・QR ペアリング・Passkey 端末・Web Push・補助 Webhook の設定モーダル。 */
export default function RemoteSettingsModal({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [status, setStatus] = useState<RemoteAccessStatusResult | null>(null);
  const action = useAction();

  useEffect(() => {
    void action.run(async () => {
      const [result] = await Promise.all([store.remoteAccessStatus(), store.loadRemoteDevices(), store.loadPushSubscriptions()]);
      setStatus(result);
    });
    // 初回表示時だけ取得し、以降はイベントで同期する。
  }, [store]);

  const refreshStatus = () => {
    void action.run(async () => {
      setStatus(await store.remoteAccessStatus());
    });
  };

  return (
    <Modal title={t("remoteSettings.title")} onClose={onClose}>
      <div data-remote-settings-root="">
        {action.failure !== null && <FailureNotice failure={action.failure} />}
        {status && <AccessStatus status={status} onRefresh={refreshStatus} refreshing={action.pending} />}
        {status && <Pairing status={status} />}
        <Devices />
        <PushSettings />
        <Webhooks />
      </div>
    </Modal>
  );
}
