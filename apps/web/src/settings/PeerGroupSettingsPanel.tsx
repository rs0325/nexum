import type {
  LocalPeerInfo,
  PeerGroupCreateInviteParams,
  PeerGroupCreateInviteResult,
  PeerGroupCreateParams,
  PeerGroupJoinParams,
  PeerGroupRecord,
  PeerGroupRole,
  PeerGroupStatusResult,
  PeerGroupUpdateSettingsParams,
  PeerMemberStatus,
  PeerMemberSummary,
} from "@nexum/rpc-types";
import { useEffect, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useAction } from "../components/useAction";
import { useCore } from "../core-store";
import type { RpcCaller } from "../daemon-client";
import "./peer-group-settings.css";

const INVITE_TTL_SECS = 60;

const STATUS_LABELS: Record<PeerMemberStatus, string> = {
  online: "peerGroup.sidebarPeerOnline",
  connecting: "peerGroup.sidebarPeerConnecting",
  offline: "peerGroup.sidebarPeerOffline",
  revoked: "peerGroup.sidebarPeerRevoked",
};

type Apply = (status: PeerGroupStatusResult) => void;

/** 空欄は `undefined`、1〜65535 の整数はその値、それ以外は `null`（不正）を返す。 */
function parsePort(text: string): number | undefined | null {
  const value = text.trim();
  if (!value) return undefined;
  if (!/^\d+$/.test(value)) return null;
  const port = Number(value);
  return port >= 1 && port <= 65535 ? port : null;
}

/** Clipboard API が使えない環境では一時的な textarea 経由でコピーする。 */
async function copyText(text: string) {
  try {
    await navigator.clipboard.writeText(text);
    return;
  } catch {
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.append(area);
    area.select();
    const copied = document.execCommand("copy");
    area.remove();
    if (!copied) throw new Error("internal_error: copy failed");
  }
}

function isSvg(text: string) {
  const svg = text.trim();
  return /^(?:<\?xml[\s\S]*?\?>\s*)?<svg[\s>]/i.test(svg) && /<\/svg>\s*$/i.test(svg);
}

function ErrorText({ error }: { error: string | null }) {
  return error ? (
    <p className="form-error nx-pg-error" role="alert">
      {error}
    </p>
  ) : null;
}

const ROLE_LABELS: Record<PeerGroupRole, string> = {
  owner: "peerGroup.roleOwner",
  member: "peerGroup.roleMember",
  viewer: "peerGroup.roleViewer",
};

function RoleBadge({ role }: { role: PeerGroupRole }) {
  const { t } = useTranslation();
  return (
    <span className="nx-pg-badge" data-role={role}>
      {t(ROLE_LABELS[role])}
    </span>
  );
}

function InlineConfirm({
  title,
  message,
  confirmLabel,
  pending,
  onConfirm,
  onCancel,
}: {
  title: string;
  message: string;
  confirmLabel: string;
  pending: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const { t } = useTranslation();

  // 設定モーダルより先に捕捉し、Escape で確認だけを閉じる。
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229 || event.key !== "Escape") return;
      event.preventDefault();
      if (!pending) onCancel();
    };
    window.addEventListener("keydown", onKeyDown, { capture: true });
    return () => window.removeEventListener("keydown", onKeyDown, { capture: true });
  }, [pending, onCancel]);

  return (
    <div className="nx-pg-confirm" role="alertdialog" aria-label={title}>
      <strong>{title}</strong>
      <p>{message}</p>
      <div className="nx-pg-actions">
        <button type="button" className="button" disabled={pending} onClick={onCancel}>
          {t("peerGroup.cancelButton")}
        </button>
        <button type="button" className="button nx-pg-danger" disabled={pending} onClick={onConfirm}>
          {confirmLabel}
        </button>
      </div>
    </div>
  );
}

function LocalPeerCard({ local }: { local: LocalPeerInfo }) {
  const { t } = useTranslation();
  const copy = useAction();
  return (
    <section className="nx-pg-card">
      <h3>{t("peerGroup.localPeerSection")}</h3>
      <dl className="nx-pg-facts">
        <dt>{t("peerGroup.localDisplayName")}</dt>
        <dd>{local.display_name}</dd>
        <dt>{t("peerGroup.localPeerId")}</dt>
        <dd className="nx-pg-inline">
          <code className="mono nx-pg-truncate" title={local.peer_id}>
            {local.peer_id}
          </code>
          <button
            type="button"
            className="icon-button ghost"
            aria-label={t("remoteSettings.copy")}
            title={t("remoteSettings.copy")}
            onClick={() => void copy.run(() => copyText(local.peer_id))}
          >
            <Icon name="copy" />
          </button>
        </dd>
        <dt>{t("peerGroup.lanPortLabel")}</dt>
        <dd className="nx-pg-inline">
          <span className="nx-pg-dot" data-active={local.lan_listener_active} />
          {local.lan_listener_active ? (local.lan_listen_port ?? "—") : t("peerGroup.sidebarPeerOffline")}
        </dd>
        <dt>{t("peerGroup.detectedLanUrlsLabel")}</dt>
        <dd>
          {local.detected_lan_urls.length === 0 ? (
            <span className="muted">{t("peerGroup.detectedLanUrlsEmpty")}</span>
          ) : (
            <ul className="nx-pg-urls">
              {local.detected_lan_urls.map((url) => (
                <li key={url} className="nx-pg-inline">
                  <code className="mono nx-pg-truncate" title={url}>
                    {url}
                  </code>
                  <button
                    type="button"
                    className="icon-button ghost"
                    aria-label={t("remoteSettings.copy")}
                    title={t("remoteSettings.copy")}
                    onClick={() => void copy.run(() => copyText(url))}
                  >
                    <Icon name="copy" />
                  </button>
                </li>
              ))}
            </ul>
          )}
        </dd>
      </dl>
      <ErrorText error={copy.error} />
    </section>
  );
}

function CreateGroupCard({ local, callRpc, apply }: { local: LocalPeerInfo; callRpc: RpcCaller; apply: Apply }) {
  const { t } = useTranslation();
  const [name, setName] = useState("");
  const [displayName, setDisplayName] = useState(local.display_name);
  const [lan, setLan] = useState(true);
  const [lanPort, setLanPort] = useState("");
  const [publicUrl, setPublicUrl] = useState("");
  const action = useAction();
  const port = parsePort(lanPort);

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!name.trim() || (lan && port === null)) return;
    const params: PeerGroupCreateParams = { name: name.trim(), enable_lan_listener: lan };
    if (displayName.trim()) params.display_name = displayName.trim();
    if (lan && port) params.lan_port = port;
    if (publicUrl.trim()) params.public_url = publicUrl.trim();
    void action.run(async () => apply(await callRpc("peer_group.create", params)));
  };

  return (
    <form className="nx-pg-card nx-pg-form" onSubmit={submit}>
      <h3>{t("peerGroup.createSectionTitle")}</h3>
      <p className="muted">{t("peerGroup.createSectionHint")}</p>
      <label>
        <span>{t("peerGroup.groupNameLabel")}</span>
        <input required value={name} placeholder={t("peerGroup.groupNamePlaceholder")} onChange={(e) => setName(e.target.value)} />
      </label>
      <label>
        <span>{t("peerGroup.localDisplayName")}</span>
        <input value={displayName} placeholder={t("peerGroup.localDisplayNamePlaceholder")} onChange={(e) => setDisplayName(e.target.value)} />
      </label>
      <label className="nx-pg-check">
        <input type="checkbox" checked={lan} onChange={(e) => setLan(e.target.checked)} />
        <span>{t("peerGroup.lanListenerLabel")}</span>
      </label>
      <p className="muted nx-pg-hint">{t("peerGroup.lanListenerHint")}</p>
      {lan && (
        <label>
          <span>{t("peerGroup.lanPortLabel")}</span>
          <input
            type="text"
            inputMode="numeric"
            value={lanPort}
            placeholder={t("peerGroup.lanPortPlaceholder")}
            aria-invalid={port === null || undefined}
            onChange={(e) => setLanPort(e.target.value)}
          />
        </label>
      )}
      <label>
        <span>{t("peerGroup.publicUrlLabel")}</span>
        <input type="url" value={publicUrl} placeholder={t("peerGroup.publicUrlPlaceholder")} onChange={(e) => setPublicUrl(e.target.value)} />
      </label>
      <p className="muted nx-pg-hint">{t("peerGroup.publicUrlHint")}</p>
      <div className="nx-pg-actions">
        <button type="submit" className="button primary" disabled={action.pending || !name.trim() || (lan && port === null)}>
          {action.pending ? t("peerGroup.creating") : t("peerGroup.createAction")}
        </button>
      </div>
      <ErrorText error={action.error} />
    </form>
  );
}

function JoinGroupCard({ callRpc, apply }: { callRpc: RpcCaller; apply: Apply }) {
  const { t } = useTranslation();
  const [inviteUri, setInviteUri] = useState("");
  const [coordinatorUrl, setCoordinatorUrl] = useState("");
  const [inviteCode, setInviteCode] = useState("");
  const [displayName, setDisplayName] = useState("");
  const action = useAction();
  const byUri = inviteUri.trim() !== "";
  const ready = byUri || (coordinatorUrl.trim() !== "" && inviteCode.trim() !== "");

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!ready) return;
    const params: PeerGroupJoinParams = byUri
      ? { invite_uri: inviteUri.trim() }
      : { coordinator_url: coordinatorUrl.trim(), invite_code: inviteCode.trim() };
    if (displayName.trim()) params.display_name = displayName.trim();
    void action.run(async () => apply(await callRpc("peer_group.join", params)));
  };

  return (
    <form className="nx-pg-card nx-pg-form" onSubmit={submit}>
      <h3>{t("peerGroup.joinSectionTitle")}</h3>
      <p className="muted">{t("peerGroup.joinSectionHint")}</p>
      <label>
        <span>{t("peerGroup.inviteUriLabel")}</span>
        <input className="mono" value={inviteUri} placeholder={t("peerGroup.inviteUriPlaceholder")} onChange={(e) => setInviteUri(e.target.value)} />
      </label>
      <div className="nx-pg-pair">
        <label>
          <span>{t("peerGroup.coordinatorUrlLabel")}</span>
          <input
            value={coordinatorUrl}
            disabled={byUri}
            placeholder={t("peerGroup.coordinatorUrlPlaceholder")}
            onChange={(e) => setCoordinatorUrl(e.target.value)}
          />
        </label>
        <label>
          <span>{t("peerGroup.inviteCodeLabel")}</span>
          <input
            className="mono"
            value={inviteCode}
            disabled={byUri}
            placeholder={t("peerGroup.inviteCodePlaceholder")}
            onChange={(e) => setInviteCode(e.target.value)}
          />
        </label>
      </div>
      <label>
        <span>
          {t("peerGroup.localDisplayName")} <span className="muted">({t("common.optional")})</span>
        </span>
        <input value={displayName} placeholder={t("peerGroup.localDisplayNamePlaceholder")} onChange={(e) => setDisplayName(e.target.value)} />
      </label>
      <div className="nx-pg-actions">
        <button type="submit" className="button primary" disabled={action.pending || !ready}>
          {action.pending ? t("peerGroup.joining") : t("peerGroup.joinAction")}
        </button>
      </div>
      <ErrorText error={action.error} />
    </form>
  );
}

function GroupSettingsCard({
  group,
  local,
  callRpc,
  apply,
}: {
  group: PeerGroupRecord;
  local: LocalPeerInfo;
  callRpc: RpcCaller;
  apply: Apply;
}) {
  const { t } = useTranslation();
  const isOwner = group.role === "owner";
  const [displayName, setDisplayName] = useState(local.display_name);
  const [groupName, setGroupName] = useState(group.name);
  const [coordinatorUrl, setCoordinatorUrl] = useState(group.coordinator_url);
  const [lan, setLan] = useState(group.lan_enabled);
  const [lanPort, setLanPort] = useState(group.lan_port?.toString() ?? "");
  const [publicUrl, setPublicUrl] = useState(group.public_url ?? "");
  const [confirmLeave, setConfirmLeave] = useState(false);
  const save = useAction();
  const reconnect = useAction();
  const leave = useAction();
  const copy = useAction();
  const port = parsePort(lanPort);

  const params: PeerGroupUpdateSettingsParams = {};
  if (displayName.trim() && displayName.trim() !== local.display_name) params.display_name = displayName.trim();
  if (isOwner) {
    if (groupName.trim() && groupName.trim() !== group.name) params.name = groupName.trim();
    if (lan !== group.lan_enabled) params.enable_lan_listener = lan;
    if (port === undefined && group.lan_port !== undefined) params.clear_lan_port = true;
    else if (port && port !== group.lan_port) params.lan_port = port;
    const url = publicUrl.trim();
    if (!url && group.public_url) params.clear_public_url = true;
    else if (url && url !== group.public_url) params.public_url = url;
  } else {
    const url = coordinatorUrl.trim();
    if (url && url !== group.coordinator_url) params.coordinator_url = url;
  }
  const changed = Object.keys(params).length > 0;

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!changed || (isOwner && port === null)) return;
    void save.run(async () => apply(await callRpc("peer_group.update_settings", params)));
  };

  const clearPublicUrl = () =>
    void save.run(async () => {
      apply(await callRpc("peer_group.update_settings", { clear_public_url: true }));
      setPublicUrl("");
    });

  const leaveGroup = () =>
    void leave.run(async () => {
      await callRpc("peer_group.leave");
      apply(await callRpc("peer_group.status"));
    });

  return (
    <form className="nx-pg-card nx-pg-form" onSubmit={submit}>
      <div className="nx-pg-card-header">
        <h3>{t("peerGroup.settingsSectionTitle")}</h3>
        <RoleBadge role={group.role} />
      </div>
      <dl className="nx-pg-facts">
        <dt>{t("peerGroup.groupNameLabel")}</dt>
        <dd>{group.name}</dd>
        <dt>{t("peerGroup.coordinatorUrlLabel")}</dt>
        <dd className="mono nx-pg-truncate" title={group.coordinator_url}>
          {group.coordinator_url}
        </dd>
        {group.candidate_urls.length > 0 && (
          <>
            <dt>{t("peerGroup.detectedLanUrlsLabel")}</dt>
            <dd>
              <ul className="nx-pg-urls">
                {group.candidate_urls.map((url) => (
                  <li key={url} className="nx-pg-inline">
                    <code className="mono nx-pg-truncate" title={url}>
                      {url}
                    </code>
                    <button
                      type="button"
                      className="icon-button ghost"
                      aria-label={t("remoteSettings.copy")}
                      title={t("remoteSettings.copy")}
                      onClick={() => void copy.run(() => copyText(url))}
                    >
                      <Icon name="copy" />
                    </button>
                  </li>
                ))}
              </ul>
            </dd>
          </>
        )}
      </dl>
      <label>
        <span>{t("peerGroup.localDisplayName")}</span>
        <input value={displayName} placeholder={t("peerGroup.localDisplayNamePlaceholder")} onChange={(e) => setDisplayName(e.target.value)} />
      </label>
      {!isOwner && (
        <label>
          <span>{t("peerGroup.coordinatorUrlLabel")}</span>
          <input
            type="url"
            value={coordinatorUrl}
            placeholder={t("peerGroup.coordinatorUrlPlaceholder")}
            onChange={(e) => setCoordinatorUrl(e.target.value)}
          />
        </label>
      )}
      {isOwner && (
        <>
          <label>
            <span>{t("peerGroup.groupNameLabel")}</span>
            <input value={groupName} placeholder={t("peerGroup.groupNamePlaceholder")} onChange={(e) => setGroupName(e.target.value)} />
          </label>
          <label className="nx-pg-check">
            <input type="checkbox" checked={lan} onChange={(e) => setLan(e.target.checked)} />
            <span>{t("peerGroup.lanListenerLabel")}</span>
          </label>
          <p className="muted nx-pg-hint">{t("peerGroup.lanListenerHint")}</p>
          <label>
            <span>{t("peerGroup.lanPortLabel")}</span>
            <input
              type="text"
              inputMode="numeric"
              value={lanPort}
              placeholder={t("peerGroup.lanPortPlaceholder")}
              aria-invalid={port === null || undefined}
              onChange={(e) => setLanPort(e.target.value)}
            />
          </label>
          <label>
            <span>{t("peerGroup.publicUrlLabel")}</span>
            <input type="url" value={publicUrl} placeholder={t("peerGroup.publicUrlPlaceholder")} onChange={(e) => setPublicUrl(e.target.value)} />
          </label>
          {group.public_url && (
            <div className="nx-pg-actions">
              <button type="button" className="button" disabled={save.pending} onClick={clearPublicUrl}>
                {t("peerGroup.clearPublicUrlAction")}
              </button>
            </div>
          )}
          <p className="muted nx-pg-hint">{t("peerGroup.publicUrlHint")}</p>
        </>
      )}
      <div className="nx-pg-actions">
        <button type="submit" className="button primary" disabled={save.pending || !changed || (isOwner && port === null)}>
          {save.pending ? t("peerGroup.savingSettings") : t("peerGroup.saveSettingsAction")}
        </button>
        <button
          type="button"
          className="button"
          disabled={reconnect.pending}
          onClick={() => void reconnect.run(async () => apply(await callRpc("peer_group.reconnect")))}
        >
          {reconnect.pending ? t("peerGroup.reconnecting") : t("peerGroup.reconnectAction")}
        </button>
        <span className="nx-pg-spacer" />
        <button type="button" className="button nx-pg-danger" onClick={() => setConfirmLeave(true)}>
          {t("peerGroup.leaveAction")}
        </button>
      </div>
      {confirmLeave && (
        <InlineConfirm
          title={t("peerGroup.leaveConfirmTitle")}
          message={t("peerGroup.leaveConfirmMessage", { name: group.name })}
          confirmLabel={t("peerGroup.leaveConfirmButton")}
          pending={leave.pending}
          onConfirm={leaveGroup}
          onCancel={() => setConfirmLeave(false)}
        />
      )}
      <ErrorText error={save.error ?? reconnect.error ?? leave.error ?? copy.error} />
    </form>
  );
}

function InviteCard({ callRpc }: { callRpc: RpcCaller }) {
  const { t } = useTranslation();
  const [inviteRole, setInviteRole] = useState<"member" | "viewer">("member");
  const [invite, setInvite] = useState<PeerGroupCreateInviteResult | null>(null);
  const [unsupportedError, setUnsupportedError] = useState<string | null>(null);
  const [now, setNow] = useState(() => Date.now());
  const [copied, setCopied] = useState(false);
  const generate = useAction();
  const copy = useAction();
  const mountedRef = useRef(true);
  const remaining = invite ? Math.max(0, Math.ceil((invite.expires_at_ms - now) / 1000)) : 0;
  const expired = invite !== null && remaining === 0;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (!invite || expired) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [invite, expired]);

  const issue = () =>
    void generate.run(async () => {
      setUnsupportedError(null);
      const params: PeerGroupCreateInviteParams =
        inviteRole === "viewer" ? { ttl_secs: INVITE_TTL_SECS, role: "viewer" } : { ttl_secs: INVITE_TTL_SECS };
      const result = await callRpc("peer_group.create_invite", params);
      if (!mountedRef.current) return;
      // 旧 Hub は role パラメータを無視して Member 招待を発行し granted_role を返さないため、
      // Viewer 招待要求時は granted_role === "viewer" を厳格に要求し誤表示・誤配布を遮断する。
      if (inviteRole === "viewer" && result.granted_role !== "viewer") {
        setInvite(null);
        setUnsupportedError(t("peerGroup.inviteViewerUnsupported"));
        return;
      }
      setCopied(false);
      setNow(Date.now());
      setInvite(result);
    });

  const copyValue = (text: string) =>
    void copy.run(async () => {
      await copyText(text);
      setCopied(true);
    });

  return (
    <section className="nx-pg-card">
      <h3>{t("peerGroup.inviteSectionTitle")}</h3>
      <fieldset className="nx-pg-role-picker">
        <legend>{t("peerGroup.inviteRoleLabel")}</legend>
        <label className="nx-pg-radio">
          <input
            type="radio"
            name="nx-pg-invite-role"
            value="member"
            checked={inviteRole === "member"}
            onChange={() => {
              setInviteRole("member");
              setUnsupportedError(null);
            }}
          />
          <span>{t("peerGroup.inviteRoleMember")}</span>
        </label>
        <label className="nx-pg-radio">
          <input
            type="radio"
            name="nx-pg-invite-role"
            value="viewer"
            checked={inviteRole === "viewer"}
            onChange={() => {
              setInviteRole("viewer");
              setUnsupportedError(null);
            }}
          />
          <span>{t("peerGroup.inviteRoleViewer")}</span>
        </label>
      </fieldset>
      {invite && !expired && (
        <div className="nx-pg-invite">
          {/* SVG は data URI の `<img>` として描画し、スクリプトを実行させない。 */}
          {isSvg(invite.qr_svg) && (
            <img
              className="nx-pg-qr"
              alt={t("peerGroup.inviteQrCaption")}
              src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(invite.qr_svg)}`}
            />
          )}
          <div className="nx-pg-invite-body">
            <div className="nx-pg-inline">
              <RoleBadge role={invite.granted_role ?? "member"} />
              <p role="timer" className="nx-pg-timer">
                {t("peerGroup.inviteExpiresIn", { seconds: remaining })}
              </p>
            </div>
            <code className="mono nx-pg-code">{invite.invite_code}</code>
            <code className="mono nx-pg-truncate" title={invite.invite_uri}>
              {invite.invite_uri}
            </code>
            <div className="nx-pg-actions">
              <button type="button" className="button" onClick={() => copyValue(invite.invite_uri)}>
                <Icon name="copy" />
                {t("peerGroup.inviteCopyUriAction")}
              </button>
              <button type="button" className="button" onClick={() => copyValue(invite.invite_code)}>
                {t("peerGroup.inviteCopyCodeAction")}
              </button>
            </div>
            {copied && (
              <p role="status" className="nx-pg-copied">
                {t("peerGroup.inviteCopied")}
              </p>
            )}
          </div>
        </div>
      )}
      {expired && <p className="muted">{t("peerGroup.inviteExpired")}</p>}
      <div className="nx-pg-actions">
        <button type="button" className="button primary" disabled={generate.pending} onClick={issue}>
          {generate.pending
            ? t("peerGroup.inviteGenerating")
            : invite
              ? t("peerGroup.inviteRegenerateAction")
              : t("peerGroup.inviteGenerateAction")}
        </button>
      </div>
      <ErrorText error={unsupportedError ?? generate.error ?? copy.error} />
    </section>
  );
}

function MembersCard({
  members,
  isOwner,
  callRpc,
  apply,
}: {
  members: PeerMemberSummary[];
  isOwner: boolean;
  callRpc: RpcCaller;
  apply: Apply;
}) {
  const { t, i18n } = useTranslation();
  const [revoking, setRevoking] = useState<PeerMemberSummary | null>(null);
  const revoke = useAction();

  const confirmRevoke = (member: PeerMemberSummary) =>
    void revoke.run(async () => {
      apply(await callRpc("peer_group.revoke_member", { peer_id: member.peer_id }));
      setRevoking(null);
    });

  return (
    <section className="nx-pg-card">
      <h3>{t("peerGroup.membersSectionTitle")}</h3>
      {members.length === 0 ? (
        <p className="muted">{t("peerGroup.membersEmpty")}</p>
      ) : (
        <ul className="nx-pg-members">
          {members.map((member) => (
            <li key={member.peer_id} className="nx-pg-member" data-status={member.status}>
              <div className="nx-pg-member-main">
                <span className="nx-pg-member-name">{member.display_name}</span>
                {member.is_self && <span className="nx-pg-badge">{t("peerGroup.thisPcBadge")}</span>}
                <RoleBadge role={member.role} />
                {member.client_only && member.role === "member" && (
                  <span className="nx-pg-badge" data-client-only="true">
                    {t("peerGroup.clientOnlyBadge")}
                  </span>
                )}
                <span className="nx-pg-pill" data-status={member.status}>
                  {t(STATUS_LABELS[member.status])}
                </span>
              </div>
              <div className="nx-pg-member-meta muted">
                <span>{t("peerGroup.memberWorkspaceCount", { count: member.workspace_count })}</span>
                <span>{t("peerGroup.memberSessionCount", { count: member.session_count })}</span>
                <span>
                  {member.last_seen_at_ms === undefined
                    ? t("peerGroup.memberNeverSeen")
                    : t("peerGroup.memberLastSeen", { time: new Date(member.last_seen_at_ms).toLocaleString(i18n.language) })}
                </span>
              </div>
              {isOwner && !member.is_self && member.status !== "revoked" && (
                <button type="button" className="button nx-pg-danger nx-pg-member-action" onClick={() => setRevoking(member)}>
                  {t("peerGroup.revokeAction")}
                </button>
              )}
              {revoking?.peer_id === member.peer_id && isOwner && !member.is_self && member.status !== "revoked" && (
                <InlineConfirm
                  title={t("peerGroup.revokeConfirmTitle")}
                  message={t("peerGroup.revokeConfirmMessage", { name: member.display_name })}
                  confirmLabel={t("peerGroup.revokeConfirmButton")}
                  pending={revoke.pending}
                  onConfirm={() => confirmRevoke(member)}
                  onCancel={() => setRevoking(null)}
                />
              )}
            </li>
          ))}
        </ul>
      )}
      <ErrorText error={revoke.error} />
    </section>
  );
}

export interface PeerGroupSettingsPanelProps {
  /** 取得済みの状態。渡すと初回取得を待たずに表示し、更新されれば表示へ反映する。 */
  initialStatus?: PeerGroupStatusResult | null;
  /** RPC の結果で状態が変わるたびに呼ぶ。呼び出し元のストア同期に使う。 */
  onStatusChange?: (status: PeerGroupStatusResult) => void;
}

/** PC グループの作成・参加・設定・招待・メンバー管理を行う設定パネル。表示時に `peer_group.status` で最新状態を取得する。 */
export function PeerGroupSettingsPanel({ initialStatus, onStatusChange }: PeerGroupSettingsPanelProps) {
  const { t } = useTranslation();
  const { connection } = useCore();
  const callRpc = connection.callRpc;
  const [status, setStatus] = useState<PeerGroupStatusResult | null>(initialStatus ?? null);
  const load = useAction();
  const mountedRef = useRef(true);
  const versionRef = useRef(0);
  const onStatusChangeRef = useRef(onStatusChange);
  onStatusChangeRef.current = onStatusChange;

  /** 後続の操作結果を古い初回取得で上書きしないよう、適用のたびに版を進める。 */
  const apply: Apply = (next) => {
    if (!mountedRef.current) return;
    versionRef.current += 1;
    setStatus(next);
    onStatusChangeRef.current?.(next);
  };

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (initialStatus) setStatus(initialStatus);
  }, [initialStatus]);

  useEffect(() => {
    let cancelled = false;
    const startVersion = versionRef.current;
    void load.run(async () => {
      const res = await callRpc("peer_group.status");
      if (!cancelled && mountedRef.current && versionRef.current === startVersion) apply(res);
    });
    return () => {
      cancelled = true;
    };
  }, [callRpc]);

  const group = status?.group;
  return (
    <div className="nx-pg" data-peer-group-settings-root="true">
      <header className="nx-pg-header">
        <h3>{t("peerGroup.title")}</h3>
        <p className="muted">{t("peerGroup.subtitle")}</p>
      </header>
      <ErrorText error={load.error} />
      {status && <LocalPeerCard local={status.local_peer} />}
      {status && !group && (
        <>
          <p className="muted">{t("peerGroup.notInGroup")}</p>
          <CreateGroupCard local={status.local_peer} callRpc={callRpc} apply={apply} />
          <JoinGroupCard callRpc={callRpc} apply={apply} />
        </>
      )}
      {status && group && (
        <>
          <GroupSettingsCard
            key={`${group.group_id}:${group.updated_at_ms}:${group.coordinator_url}:${group.public_url ?? ""}:${status.local_peer.display_name}`}
            group={group}
            local={status.local_peer}
            callRpc={callRpc}
            apply={apply}
          />
          {group.role === "owner" && <InviteCard callRpc={callRpc} />}
          <MembersCard members={status.members} isOwner={group.role === "owner"} callRpc={callRpc} apply={apply} />
        </>
      )}
    </div>
  );
}

export default PeerGroupSettingsPanel;
