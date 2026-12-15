import type {
  HostKeyPolicy,
  LeaseConflictPolicy,
  LeaseRecord,
  RemoteAuthConfig,
  RemoteTargetRecord,
  RemoteTargetTestResult,
  RemoteTransportKind,
} from "@nexum/rpc-types";
import { useEffect, useMemo, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { PathPickerInput } from "../components/PathPickerInput";
import { useAction } from "../components/useAction";
import { isLeaseEnded, useCore, useCoreState } from "../core-store";
import { formatUserErrorMessage } from "../errors/formatUserError";
import { formatTime, parsePort, RevokeLeaseButton, RpcErrorNotice, useNow, useVisibleTargets } from "./remoteShared";

const DIRECT_TRANSPORTS = ["direct_ssh", "proxy_jump", "proxy_command"] as const;
const AUTH_KINDS: RemoteAuthConfig["kind"][] = ["ssh_agent", "private_key_file", "keyring_private_key", "cloud_iam_cli"];
const HOST_KEY_KINDS: HostKeyPolicy["kind"][] = ["strict_known_hosts", "accept_new", "pinned_sha256"];
const POLICIES: LeaseConflictPolicy[] = ["auto_queue", "ask_attention", "fail_fast"];
const DEFAULT_TTL_MS = 300_000;
const DEFAULT_GRACE_MS = 30_000;
const AUDIT_DISPLAY_LIMIT = 200;

function TargetForm({ workspaceId, targets, onDone }: { workspaceId: string; targets: RemoteTargetRecord[]; onDone: () => void }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const presets = useCoreState((s) => s.cloudPresets);
  const action = useAction();
  const [name, setName] = useState("");
  const [host, setHost] = useState("");
  const [port, setPort] = useState("22");
  const [osUser, setOsUser] = useState("");
  const [connection, setConnection] = useState<string>("direct_ssh");
  const [jumpTargetId, setJumpTargetId] = useState("");
  const [proxyArgv, setProxyArgv] = useState("");
  const [cloudParams, setCloudParams] = useState<Record<string, string>>({});
  const [authKind, setAuthKind] = useState<RemoteAuthConfig["kind"]>("ssh_agent");
  const [keyPath, setKeyPath] = useState("");
  const [keyringRef, setKeyringRef] = useState("");
  const [passphrase, setPassphrase] = useState("");
  const [hostKeyKind, setHostKeyKind] = useState<HostKeyPolicy["kind"]>("strict_known_hosts");
  const [fingerprint, setFingerprint] = useState("");
  const [policy, setPolicy] = useState<LeaseConflictPolicy>("auto_queue");
  const [scoped, setScoped] = useState(true);
  const [portInvalid, setPortInvalid] = useState(false);

  const [presetId, profileId] = connection.startsWith("preset:") ? connection.slice(7).split(":") : [];
  const preset = presets.find((p) => p.preset_id === presetId);
  const profile = preset?.profiles.find((p) => p.profile_id === profileId);
  const transport: RemoteTransportKind = profile?.transport ?? (connection as RemoteTransportKind);

  const auth = (): RemoteAuthConfig => {
    switch (authKind) {
      case "private_key_file":
        return { kind: "private_key_file", key_path: keyPath.trim() };
      case "keyring_private_key":
        return { kind: "keyring_private_key", keyring_ref: keyringRef.trim() };
      default:
        return { kind: authKind };
    }
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    // パスフレーズは送信と同時に入力欄から消し、コンポーネントにも残さない。
    const secret = authKind === "private_key_file" ? passphrase : "";
    setPassphrase("");
    const sshPort = parsePort(port);
    setPortInvalid(sshPort === null);
    if (sshPort === null) return;
    const hostKey: HostKeyPolicy =
      hostKeyKind === "pinned_sha256" ? { kind: hostKeyKind, fingerprint: fingerprint.trim() } : { kind: hostKeyKind };
    void action
      .run(() =>
        store.createRemoteTarget({
          ...(scoped ? { workspace_id: workspaceId } : {}),
          name: name.trim(),
          transport,
          host: host.trim(),
          port: sshPort,
          default_os_user: osUser.trim(),
          allow_subscopes: false,
          default_conflict_policy: policy,
          default_ttl_ms: DEFAULT_TTL_MS,
          default_grace_period_ms: DEFAULT_GRACE_MS,
          auth: auth(),
          host_key_policy: hostKey,
          ...(transport === "proxy_jump" && jumpTargetId ? { jump_target_id: jumpTargetId } : {}),
          proxy_command_argv:
            transport === "proxy_command" ? proxyArgv.split("\n").map((arg) => arg.trim()).filter(Boolean) : [],
          ...(preset ? { cloud_preset_id: preset.preset_id } : {}),
          cloud_params: profile ? Object.fromEntries(profile.required_params.map((key) => [key, (cloudParams[key] ?? "").trim()])) : {},
          ...(secret ? { passphrase: secret } : {}),
        }),
      )
      .then((ok) => ok && onDone());
  };

  return (
    <form className="rp-form" onSubmit={submit} aria-label={t("remotes.add")}>
      <label>
        <span>{t("remotes.name")}</span>
        <input required value={name} onChange={(e) => setName(e.target.value)} />
      </label>
      <label>
        <span>{t("clouds.preset")}</span>
        <select
          value={connection}
          onChange={(e) => {
            setConnection(e.target.value);
            setCloudParams({});
          }}
        >
          {DIRECT_TRANSPORTS.map((kind) => (
            <option key={kind} value={kind}>
              {t(`remotes.transportKind.${kind}`)}
            </option>
          ))}
          {presets.flatMap((p) =>
            p.profiles.map((prof) => (
              <option key={`${p.preset_id}:${prof.profile_id}`} value={`preset:${p.preset_id}:${prof.profile_id}`}>
                {`${p.display_name} / ${prof.display_name}`}
              </option>
            )),
          )}
        </select>
      </label>
      {preset?.unsupported_notice_i18n_key && (
        <p className="rp-banner rp-wide" role="note" data-notice={preset.unsupported_notice_i18n_key}>
          {t(preset.unsupported_notice_i18n_key)}
        </p>
      )}
      {preset && !preset.available && (
        <p className="rp-banner rp-wide" data-tone="error">
          {t("clouds.unavailable", { binaries: preset.missing_binaries.join(", ") })}
        </p>
      )}
      <label>
        <span>{t("remotes.host")}</span>
        <input className="mono" required value={host} onChange={(e) => setHost(e.target.value)} />
      </label>
      <label>
        <span>{t("remotes.port")}</span>
        <input type="number" min={1} max={65535} required value={port} onChange={(e) => setPort(e.target.value)} />
      </label>
      <label>
        <span>{t("remotes.osUser")}</span>
        <input className="mono" required value={osUser} onChange={(e) => setOsUser(e.target.value)} />
      </label>
      {profile?.required_params.map((key) => (
        <label key={key}>
          <span className="mono">{key}</span>
          <input
            className="mono"
            required
            value={cloudParams[key] ?? ""}
            onChange={(e) => setCloudParams({ ...cloudParams, [key]: e.target.value })}
          />
        </label>
      ))}
      {transport === "proxy_jump" && (
        <label>
          <span>{t("remotes.jumpTarget")}</span>
          <select required value={jumpTargetId} onChange={(e) => setJumpTargetId(e.target.value)}>
            <option value="" />
            {targets.map((target) => (
              <option key={target.target_id} value={target.target_id}>
                {target.name}
              </option>
            ))}
          </select>
        </label>
      )}
      {transport === "proxy_command" && (
        <label className="rp-wide">
          <span>{t("remotes.proxyCommand")}</span>
          <textarea className="mono" required rows={3} value={proxyArgv} onChange={(e) => setProxyArgv(e.target.value)} />
        </label>
      )}
      <label>
        <span>{t("remotes.auth")}</span>
        <select value={authKind} onChange={(e) => setAuthKind(e.target.value as RemoteAuthConfig["kind"])}>
          {AUTH_KINDS.map((kind) => (
            <option key={kind} value={kind}>
              {t(`remotes.authKind.${kind}`)}
            </option>
          ))}
        </select>
      </label>
      {authKind === "private_key_file" && (
        <>
          <PathPickerInput label={t("remotes.keyPath")} fieldClassName="rp-wide" mode="file" required defaultPath="~/.ssh" value={keyPath} onChange={setKeyPath} />
          <label>
            <span>{t("remotes.passphrase")}</span>
            <input
              type="password"
              autoComplete="off"
              value={passphrase}
              placeholder={t("common.optional")}
              onChange={(e) => setPassphrase(e.target.value)}
            />
          </label>
        </>
      )}
      {authKind === "keyring_private_key" && (
        <label>
          <span>{t("remotes.keyringRef")}</span>
          <input className="mono" required value={keyringRef} onChange={(e) => setKeyringRef(e.target.value)} />
        </label>
      )}
      <label>
        <span>{t("remotes.hostKey")}</span>
        <select value={hostKeyKind} onChange={(e) => setHostKeyKind(e.target.value as HostKeyPolicy["kind"])}>
          {HOST_KEY_KINDS.map((kind) => (
            <option key={kind} value={kind}>
              {t(`remotes.hostKeyKind.${kind}`)}
            </option>
          ))}
        </select>
      </label>
      {hostKeyKind === "pinned_sha256" && (
        <label>
          <span>{t("remotes.fingerprint")}</span>
          <input className="mono" required value={fingerprint} onChange={(e) => setFingerprint(e.target.value)} />
        </label>
      )}
      <label>
        <span>{t("remotes.conflictPolicy")}</span>
        <select value={policy} onChange={(e) => setPolicy(e.target.value as LeaseConflictPolicy)}>
          {POLICIES.map((p) => (
            <option key={p} value={p}>
              {t(`remotes.policy.${p}`)}
            </option>
          ))}
        </select>
      </label>
      <label className="checkbox">
        <input type="checkbox" checked={scoped} onChange={(e) => setScoped(e.target.checked)} />
        <span>{t("remotes.workspaceScoped")}</span>
      </label>
      <div className="rp-row rp-wide">
        <button type="submit" className="button primary" disabled={action.pending}>
          {t("common.create")}
        </button>
        {portInvalid && (
          <span className="rp-error" role="alert">
            {t("remotes.invalidPort")}
          </span>
        )}
        <RpcErrorNotice failure={action.failure} />
      </div>
    </form>
  );
}

function TargetRow({ target }: { target: RemoteTargetRecord }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const test = useAction();
  const remove = useAction();
  const [result, setResult] = useState<RemoteTargetTestResult | null>(null);
  const runTest = () =>
    void test.run(async () => {
      setResult(null);
      setResult(await store.testRemoteTarget({ target_id: target.target_id }));
    });
  return (
    <tr>
      <td>{target.name}</td>
      <td className="mono">{`${target.default_os_user}@${target.host}:${target.port}`}</td>
      <td>{t(`remotes.transportKind.${target.transport}`)}</td>
      <td>
        <div className="rp-row">
          <button type="button" className="button" disabled={test.pending} onClick={runTest}>
            {t("remotes.test")}
          </button>
          {result && (
            <span className={result.reachable ? "tag accent" : "tag"} role="status">
              {result.reachable
                ? t("remotes.testOk", { latency: result.latency_ms })
                : result.message
                  ? formatUserErrorMessage(result.message, "remotes.testFailed")
                  : t("remotes.testFailed")}
            </span>
          )}
          <button
            type="button"
            className="icon-button ghost"
            aria-label={t("remotes.delete", { name: target.name })}
            title={t("remotes.delete", { name: target.name })}
            disabled={remove.pending}
            onClick={() => void remove.run(() => store.deleteRemoteTarget(target.target_id))}
          >
            <Icon name="trash" />
          </button>
        </div>
        <RpcErrorNotice failure={test.failure ?? remove.failure} />
      </td>
    </tr>
  );
}

function remainingMs(lease: LeaseRecord, now: number): number | undefined {
  const until = lease.state === "grace_period" ? lease.grace_until_ms : lease.state === "active" ? lease.expires_at_ms : undefined;
  return until === undefined ? undefined : Math.max(0, until - now);
}

function LeaseTable({ leases, targetNames }: { leases: LeaseRecord[]; targetNames: Map<string, string> }) {
  const { t } = useTranslation();
  const now = useNow();
  if (leases.length === 0) return <p className="muted">{t("leases.empty")}</p>;
  return (
    <table className="rp-table">
      <thead>
        <tr>
          <th>{t("leases.stateLabel")}</th>
          <th>{t("leases.holder")}</th>
          <th>{t("leases.key")}</th>
          <th>{t("leases.epoch")}</th>
          <th>{t("leases.remaining")}</th>
          <th />
        </tr>
      </thead>
      <tbody>
        {leases.map((lease) => {
          const remaining = remainingMs(lease, now);
          return (
            <tr key={lease.lease_id} data-lease-id={lease.lease_id} data-state={lease.state}>
              <td>
                <span className="tag">{t(`leases.state.${lease.state}`)}</span>
                {lease.queue_position !== undefined && ` #${lease.queue_position}`}
              </td>
              <td>{lease.holder_label}</td>
              <td className="mono">
                {`${lease.key.os_user}@${targetNames.get(lease.key.target_id) ?? lease.key.target_id} [${lease.key.scope}]`}
              </td>
              <td className="mono">{lease.lease_epoch}</td>
              <td className="mono">{remaining === undefined ? "—" : t("leases.seconds", { count: Math.ceil(remaining / 1000) })}</td>
              <td>
                <RevokeLeaseButton leaseId={lease.lease_id} />
              </td>
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}

function AuditSection({ targets, initialTargetId }: { targets: RemoteTargetRecord[]; initialTargetId?: string }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const logs = useCoreState((s) => s.remoteAuditLogs);
  const [filter, setFilter] = useState(initialTargetId ?? "");
  const [failure, setFailure] = useState<unknown>(null);
  useEffect(() => {
    let current = true;
    setFailure(null);
    store
      .loadRemoteAudit({ ...(filter ? { target_id: filter } : {}), limit: 100 })
      .catch((err: unknown) => current && setFailure(err));
    return () => {
      current = false;
    };
  }, [store, filter]);
  const names = useMemo(() => new Map(targets.map((target) => [target.target_id, target.name])), [targets]);
  const visible = useMemo(
    () => logs.filter((entry) => !filter || entry.target_id === filter).slice(0, AUDIT_DISPLAY_LIMIT),
    [logs, filter],
  );
  return (
    <section className="rp-section" aria-label={t("audit.title")}>
      <header className="rp-section-header">
        <h2>{t("audit.title")}</h2>
        <select aria-label={t("audit.filter")} value={filter} onChange={(e) => setFilter(e.target.value)}>
          <option value="">{t("audit.filterAll")}</option>
          {targets.map((target) => (
            <option key={target.target_id} value={target.target_id}>
              {target.name}
            </option>
          ))}
        </select>
      </header>
      <RpcErrorNotice failure={failure} />
      {visible.length === 0 ? (
        <p className="muted">{t("audit.empty")}</p>
      ) : (
        <div className="rp-scroll">
          <table className="rp-table">
            <tbody>
              {visible.map((entry) => (
                <tr key={entry.audit_id} data-outcome={entry.outcome}>
                  <td className="mono">{formatTime(entry.created_at_ms)}</td>
                  <td className="mono">{entry.action}</td>
                  <td>
                    <span className="tag">{t(`audit.outcome.${entry.outcome}`)}</span>
                  </td>
                  <td className="mono">{`${entry.os_user}@${names.get(entry.target_id) ?? entry.target_id} [${entry.scope}]`}</td>
                  <td className="mono">{entry.command_or_path_masked}</td>
                  <td className="mono">{entry.lease_epoch ?? ""}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}

/**
 * リモートターゲット管理・リース稼働状況・待機列・監査ログをまとめたリース監視パネル。
 *
 * マウント時にプリセット・ターゲット・リースを取得し、以降は `lease_*` / `remote_*` イベントで更新する。
 */
export default function LeaseMonitorPanel({ workspaceId, targetId }: { workspaceId: string; targetId?: string }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const targets = useVisibleTargets(workspaceId);
  const leases = useCoreState((s) => s.leases);
  const queues = useCoreState((s) => s.leaseQueuesByKey);
  const [formOpen, setFormOpen] = useState(false);
  const [loadFailure, setLoadFailure] = useState<unknown>(null);

  useEffect(() => {
    setLoadFailure(null);
    Promise.all([store.loadCloudPresets(), store.loadRemoteTargets(workspaceId), store.loadLeases()]).catch(setLoadFailure);
  }, [store, workspaceId]);

  const targetNames = useMemo(() => new Map(targets.map((target) => [target.target_id, target.name])), [targets]);
  const liveLeases = useMemo(
    () => leases.filter((lease) => !isLeaseEnded(lease) && (!targetId || lease.key.target_id === targetId)),
    [leases, targetId],
  );
  const visibleQueues = useMemo(
    () =>
      Object.values(queues).filter(
        (queue) =>
          queue.queued_leases.length > 0 &&
          targetNames.has(queue.target_id) &&
          (!targetId || queue.target_id === targetId),
      ),
    [queues, targetNames, targetId],
  );

  return (
    <div className="rp-panel" data-lease-monitor-panel-root="true">
      <RpcErrorNotice failure={loadFailure} />
      <section className="rp-section" aria-label={t("remotes.title")}>
        <header className="rp-section-header">
          <h2>{t("remotes.title")}</h2>
          <button type="button" className="button" aria-expanded={formOpen} onClick={() => setFormOpen(!formOpen)}>
            {formOpen ? t("common.close") : t("remotes.add")}
          </button>
        </header>
        {formOpen && <TargetForm workspaceId={workspaceId} targets={targets} onDone={() => setFormOpen(false)} />}
        {targets.length === 0 ? (
          <p className="muted">{t("remotes.empty")}</p>
        ) : (
          <table className="rp-table">
            <tbody>
              {targets.map((target) => (
                <TargetRow key={target.target_id} target={target} />
              ))}
            </tbody>
          </table>
        )}
      </section>
      <section className="rp-section" aria-label={t("leases.title")}>
        <header className="rp-section-header">
          <h2>{t("leases.title")}</h2>
        </header>
        <LeaseTable leases={liveLeases} targetNames={targetNames} />
        {visibleQueues.map((queue) => (
          <div key={`${queue.target_id}::${queue.os_user}`} className="rp-row" data-queue={`${queue.target_id}::${queue.os_user}`}>
            <span className="mono">
              {t("leases.queueHeader", {
                osUser: queue.os_user,
                target: targetNames.get(queue.target_id) ?? queue.target_id,
                epoch: queue.current_fencing_epoch,
              })}
            </span>
            {queue.queued_leases.map((lease) => (
              <span key={lease.lease_id} className="tag">
                {`#${lease.queue_position ?? "?"} ${lease.holder_label}`}
              </span>
            ))}
          </div>
        ))}
      </section>
      <AuditSection targets={targets} initialTargetId={targetId} />
    </div>
  );
}
