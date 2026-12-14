import type {
  AttentionItem,
  DbEngineKind,
  DbProfileRecord,
  DbQueryOutcome,
  DbSchemaSnapshot,
  DbTunnelConfig,
  JsonValue,
  LeaseToken,
  SqlClassification,
} from "@nexum/rpc-types";
import { useEffect, useMemo, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { PathPickerInput } from "../components/PathPickerInput";
import { useAction } from "../components/useAction";
import { isLeaseHeld, leaseToken, useCore, useCoreState } from "../core-store";
import { parsePort, RpcErrorNotice, useLatestRequest, useVisibleTargets } from "./remoteShared";

const ENGINES: DbEngineKind[] = ["sqlite", "postgres", "mysql"];
const DEFAULT_PORTS: Record<DbEngineKind, string> = { sqlite: "", postgres: "5432", mysql: "3306" };
export const CLASSIFY_DEBOUNCE_MS = 300;
const MAX_ROWS = 500;
const EMPTY_PROFILES: DbProfileRecord[] = [];
const SQLITE_FILTERS = [{ name: "SQLite Database", extensions: ["sqlite", "db", "sqlite3"] }];

function ProfileForm({ workspaceId, onDone }: { workspaceId: string; onDone: () => void }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const targets = useVisibleTargets(workspaceId);
  const workspaceRoot = useCoreState((s) => s.workspaces[workspaceId]?.root_path);
  const action = useAction();
  const [name, setName] = useState("");
  const [engine, setEngine] = useState<DbEngineKind>("postgres");
  const [host, setHost] = useState("");
  const [port, setPort] = useState(DEFAULT_PORTS.postgres);
  const [database, setDatabase] = useState("");
  const [username, setUsername] = useState("");
  const [sqlitePath, setSqlitePath] = useState("");
  const [password, setPassword] = useState("");
  const [tunnelKind, setTunnelKind] = useState<DbTunnelConfig["kind"]>("direct");
  const [tunnelTargetId, setTunnelTargetId] = useState("");
  const [tunnelOsUser, setTunnelOsUser] = useState("");
  const [tunnelScope, setTunnelScope] = useState("*");
  const [remoteHost, setRemoteHost] = useState("127.0.0.1");
  const [remotePort, setRemotePort] = useState(DEFAULT_PORTS.postgres);
  const [readOnly, setReadOnly] = useState(true);
  const [portInvalid, setPortInvalid] = useState(false);
  const sqlite = engine === "sqlite";
  // SQLite はローカルファイルを開くため、トンネルは直接接続だけを選べる。
  const viaLease = !sqlite && tunnelKind === "via_ssh_lease";

  const submit = (event: FormEvent) => {
    event.preventDefault();
    // パスワードは送信と同時に入力欄から消し、コンポーネントにも残さない。
    const secret = sqlite ? "" : password;
    setPassword("");
    const dbPort = sqlite ? null : parsePort(port);
    const tunnelPort = viaLease ? parsePort(remotePort) : null;
    if ((!sqlite && dbPort === null) || (viaLease && tunnelPort === null)) {
      setPortInvalid(true);
      return;
    }
    setPortInvalid(false);
    const target = targets.find((item) => item.target_id === tunnelTargetId);
    const tunnel: DbTunnelConfig =
      tunnelPort !== null
        ? {
            kind: "via_ssh_lease",
            target_id: tunnelTargetId,
            os_user: tunnelOsUser.trim() || (target?.default_os_user ?? ""),
            scope: tunnelScope.trim() || "*",
            remote_host: remoteHost.trim(),
            remote_port: tunnelPort,
          }
        : { kind: "direct" };
    void action
      .run(() =>
        store.createDbProfile({
          workspace_id: workspaceId,
          name: name.trim(),
          engine,
          database_name: sqlite ? "" : database.trim(),
          ...(dbPort === null
            ? { sqlite_path: sqlitePath.trim() }
            : {
                host: host.trim(),
                port: dbPort,
                ...(username.trim() ? { username: username.trim() } : {}),
                ...(secret ? { password: secret } : {}),
              }),
          tunnel,
          read_only_mode: readOnly,
        }),
      )
      .then((ok) => ok && onDone());
  };

  return (
    <form className="rp-form" onSubmit={submit} aria-label={t("dbInspector.add")}>
      <label>
        <span>{t("dbInspector.name")}</span>
        <input required value={name} onChange={(e) => setName(e.target.value)} />
      </label>
      <label>
        <span>{t("dbInspector.engine")}</span>
        <select
          value={engine}
          onChange={(e) => {
            const next = e.target.value as DbEngineKind;
            setEngine(next);
            setPassword("");
            setPortInvalid(false);
            if (next === "sqlite") {
              setTunnelKind("direct");
            } else {
              setPort(DEFAULT_PORTS[next]);
              setRemotePort(DEFAULT_PORTS[next]);
            }
          }}
        >
          {ENGINES.map((kind) => (
            <option key={kind} value={kind}>
              {t(`dbInspector.engineKind.${kind}`)}
            </option>
          ))}
        </select>
      </label>
      {sqlite ? (
        <PathPickerInput
          label={t("dbInspector.sqlitePath")}
          fieldClassName="rp-wide"
          mode="file"
          required
          defaultPath={workspaceRoot}
          filters={SQLITE_FILTERS}
          value={sqlitePath}
          onChange={setSqlitePath}
        />
      ) : (
        <>
          <label>
            <span>{t("dbInspector.host")}</span>
            <input className="mono" required value={host} onChange={(e) => setHost(e.target.value)} />
          </label>
          <label>
            <span>{t("dbInspector.port")}</span>
            <input type="number" min={1} max={65535} required value={port} onChange={(e) => setPort(e.target.value)} />
          </label>
          <label>
            <span>{t("dbInspector.database")}</span>
            <input className="mono" required value={database} onChange={(e) => setDatabase(e.target.value)} />
          </label>
          <label>
            <span>{t("dbInspector.username")}</span>
            <input className="mono" value={username} onChange={(e) => setUsername(e.target.value)} />
          </label>
          <label>
            <span>{t("dbInspector.password")}</span>
            <input
              type="password"
              autoComplete="off"
              value={password}
              placeholder={t("common.optional")}
              onChange={(e) => setPassword(e.target.value)}
            />
          </label>
        </>
      )}
      {!sqlite && (
        <label>
          <span>{t("dbInspector.tunnel")}</span>
          <select value={tunnelKind} onChange={(e) => setTunnelKind(e.target.value as DbTunnelConfig["kind"])}>
            <option value="direct">{t("dbInspector.tunnelKind.direct")}</option>
            <option value="via_ssh_lease">{t("dbInspector.tunnelKind.via_ssh_lease")}</option>
          </select>
        </label>
      )}
      {viaLease && (
        <>
          <label>
            <span>{t("sftp.target")}</span>
            <select required value={tunnelTargetId} onChange={(e) => setTunnelTargetId(e.target.value)}>
              <option value="" />
              {targets.map((target) => (
                <option key={target.target_id} value={target.target_id}>
                  {target.name}
                </option>
              ))}
            </select>
          </label>
          <label>
            <span>{t("remotes.osUser")}</span>
            <input className="mono" value={tunnelOsUser} placeholder={t("common.optional")} onChange={(e) => setTunnelOsUser(e.target.value)} />
          </label>
          <label>
            <span>{t("dbInspector.scope")}</span>
            <input className="mono" value={tunnelScope} onChange={(e) => setTunnelScope(e.target.value)} />
          </label>
          <label>
            <span>{t("dbInspector.remoteHost")}</span>
            <input className="mono" required value={remoteHost} onChange={(e) => setRemoteHost(e.target.value)} />
          </label>
          <label>
            <span>{t("dbInspector.remotePort")}</span>
            <input type="number" min={1} max={65535} required value={remotePort} onChange={(e) => setRemotePort(e.target.value)} />
          </label>
        </>
      )}
      <label className="checkbox">
        <input type="checkbox" checked={readOnly} onChange={(e) => setReadOnly(e.target.checked)} />
        <span>{t("dbInspector.readOnly")}</span>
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

function SchemaTree({ schema }: { schema: DbSchemaSnapshot }) {
  const { t } = useTranslation();
  if (schema.tables.length === 0) return <p className="muted">{t("dbInspector.noTables")}</p>;
  return (
    <div className="rp-scroll">
      {schema.tables.map((table) => {
        const name = table.schema ? `${table.schema}.${table.name}` : table.name;
        return (
          <details key={name} className="rp-tree" data-table={name}>
            <summary className="mono">{name}</summary>
            <ul className="rp-tree">
              {table.columns.map((column) => (
                <li key={column.name} className="mono">
                  {`${column.name} ${column.data_type} ${column.nullable ? "NULL" : "NOT NULL"}`}
                  {column.is_primary_key && <span className="tag accent">PK</span>}
                </li>
              ))}
            </ul>
            {table.foreign_keys.length > 0 && (
              <ul className="rp-tree" aria-label={t("dbInspector.foreignKeys")}>
                {table.foreign_keys.map((fk, i) => (
                  <li key={fk.name ?? i} className="mono">
                    {`FK (${fk.columns.join(", ")}) → ${fk.referenced_table} (${fk.referenced_columns.join(", ")})`}
                  </li>
                ))}
              </ul>
            )}
            {table.indexes.length > 0 && (
              <ul className="rp-tree" aria-label={t("dbInspector.indexes")}>
                {table.indexes.map((index) => (
                  <li key={index.name} className="mono">
                    {`${index.unique ? "UNIQUE " : ""}INDEX ${index.name} (${index.columns.join(", ")})`}
                  </li>
                ))}
              </ul>
            )}
          </details>
        );
      })}
    </div>
  );
}

function ClassificationPill({ classification }: { classification: SqlClassification }) {
  const { t } = useTranslation();
  return (
    <span className="rp-pill" data-kind={classification.kind} role="status">
      {classification.kind === "read_only"
        ? t("dbInspector.readOnlyPill")
        : `${t("dbInspector.writeGatedPill")} · ${t(`dbInspector.reason.${classification.reason}`)}`}
    </span>
  );
}

function cell(value: JsonValue): string {
  return value === null ? "NULL" : typeof value === "string" ? value : JSON.stringify(value);
}

/** 承認待ちになった SQL 実行。承認後の再実行 1 回だけ `approval_attention_id` に使う。 */
interface PendingApproval {
  attentionId: string;
  profileId: string;
  sql: string;
}

function isApproved(item: AttentionItem | undefined): boolean {
  if (item?.status !== "resolved") return false;
  const summary = item.resolution_summary ?? "";
  return !summary.startsWith("denied") && summary !== "selected:deny";
}

function QueryResult({
  outcome,
  attention,
  approved,
  rerunDisabled,
  onRerun,
  onOpenInbox,
}: {
  outcome: DbQueryOutcome;
  attention: AttentionItem | undefined;
  approved: boolean;
  rerunDisabled: boolean;
  onRerun: () => void;
  onOpenInbox: (attentionId: string) => void;
}) {
  const { t } = useTranslation();
  if (outcome.status === "approval_pending" && approved) {
    return (
      <div className="rp-banner" role="status" data-approval-granted={outcome.attention_id}>
        <p>{t("dbInspector.approvalGranted")}</p>
        <button type="button" className="button primary" disabled={rerunDisabled} onClick={onRerun}>
          {t("dbInspector.rerunApproved")}
        </button>
      </div>
    );
  }
  if (outcome.status === "approval_pending" && attention && attention.status !== "pending") {
    return (
      <p className="rp-banner" role="note" data-approval-rejected={outcome.attention_id}>
        {t("dbInspector.approvalRejected")}
      </p>
    );
  }
  if (outcome.status === "approval_pending") {
    return (
      <div className="rp-banner" role="alert" data-approval-pending={outcome.attention_id}>
        <p>{t("dbInspector.approvalPending")}</p>
        <ClassificationPill classification={outcome.classification} />
        <p className="mono">{`sha256 ${outcome.sql_sha256}`}</p>
        <button type="button" className="button primary" onClick={() => onOpenInbox(outcome.attention_id)}>
          {t("dbInspector.openInbox")}
        </button>
      </div>
    );
  }
  return (
    <div className="rp-section">
      <p className="muted">
        {t("dbInspector.elapsed", { ms: outcome.elapsed_ms })}
        {outcome.rows_affected !== undefined && ` · ${t("dbInspector.rowsAffected", { count: outcome.rows_affected })}`}
      </p>
      {outcome.truncated && (
        <p className="rp-banner" role="note">
          {t("dbInspector.truncated", { limit: MAX_ROWS })}
        </p>
      )}
      {outcome.columns.length > 0 && (
        <div className="rp-scroll">
          <table className="rp-table mono">
            <thead>
              <tr>
                {outcome.columns.map((column, i) => (
                  <th key={`${column.name}:${i}`}>{column.name}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {outcome.rows.map((row, i) => (
                <tr key={i}>
                  {row.map((value, j) => (
                    <td key={j}>{cell(value)}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

/**
 * 対象 DB のプロファイル管理・スキーマ閲覧・SQL 実行パネル。
 *
 * 入力中の SQL はデバウンスして `db.classify_sql` で判定し、write-gated の実行は
 * `ApprovalPending` として Attention Inbox の承認へ誘導する。
 */
export default function DbInspectorPanel({
  workspaceId,
  profileId: initialProfileId,
  onOpenInbox,
}: {
  workspaceId: string;
  profileId?: string;
  onOpenInbox: (attentionId: string) => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const profiles = useCoreState((s) => s.dbProfilesByWorkspace[workspaceId]) ?? EMPTY_PROFILES;
  const leases = useCoreState((s) => s.leases);
  const [pendingApproval, setPendingApproval] = useState<PendingApproval | null>(null);
  const [profileId, setProfileId] = useState(initialProfileId ?? "");
  const [formOpen, setFormOpen] = useState(false);
  const [schema, setSchema] = useState<DbSchemaSnapshot | null>(null);
  const [sql, setSql] = useState("");
  const [classification, setClassification] = useState<SqlClassification | null>(null);
  const [classifyFailure, setClassifyFailure] = useState<unknown>(null);
  const [outcome, setOutcome] = useState<DbQueryOutcome | null>(null);
  const approvalId = outcome?.status === "approval_pending" ? outcome.attention_id : undefined;
  const approvalAttention = useCoreState((s) => (approvalId ? s.attentionItems[approvalId] : undefined));
  const [loadFailure, setLoadFailure] = useState<unknown>(null);
  // プロファイル切替で、切替前のスキーマ取得・実行の応答とエラーを捨てる。
  const inspect = useLatestRequest();
  const query = useLatestRequest();
  const remove = useAction();

  useEffect(() => {
    setLoadFailure(null);
    Promise.all([store.loadDbProfiles(workspaceId), store.loadRemoteTargets(workspaceId), store.loadLeases()]).catch(
      setLoadFailure,
    );
  }, [store, workspaceId]);

  const profile = profiles.find((p) => p.profile_id === profileId) ?? (profileId ? undefined : profiles[0]);
  const engine = profile?.engine;

  /** SSH リース経由のプロファイルは、該当キーを保持中のリースのトークンを添える。 */
  const token = useMemo((): LeaseToken | undefined => {
    const tunnel = profile?.tunnel;
    if (tunnel?.kind !== "via_ssh_lease") return undefined;
    const held = leases.find(
      (lease) =>
        isLeaseHeld(lease) &&
        lease.key.target_id === tunnel.target_id &&
        lease.key.os_user === tunnel.os_user &&
        lease.key.scope === tunnel.scope,
    );
    return held && leaseToken(held);
  }, [profile, leases]);

  const leaseMissing = profile?.tunnel.kind === "via_ssh_lease" && !token;

  useEffect(() => {
    inspect.reset();
    query.reset();
    setSchema(null);
    setOutcome(null);
    setPendingApproval(null);
  }, [profile?.profile_id, workspaceId]);

  // 承認されなかった・別の SQL に変わった承認は、不整合な `approval_attention_id` を送らないよう破棄する。
  useEffect(() => {
    if (!pendingApproval) return;
    if (pendingApproval.sql !== sql || pendingApproval.profileId !== profile?.profile_id) {
      setPendingApproval(null);
      setOutcome(null);
    } else if (approvalAttention && approvalAttention.status !== "pending" && !isApproved(approvalAttention)) {
      setPendingApproval(null);
    }
  }, [pendingApproval, approvalAttention, sql, profile?.profile_id]);

  const approved = pendingApproval?.attentionId === approvalId && isApproved(approvalAttention);

  useEffect(() => {
    setClassification(null);
    setClassifyFailure(null);
    if (!engine || !sql.trim()) return;
    let current = true;
    const timer = setTimeout(() => {
      store
        .classifySql({ engine, sql })
        .then((result) => current && setClassification(result))
        .catch((err: unknown) => current && setClassifyFailure(err));
    }, CLASSIFY_DEBOUNCE_MS);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  }, [store, engine, sql]);

  const loadSchema = () => {
    if (!profile || leaseMissing) return;
    const params = { profile_id: profile.profile_id, ...(token ? { lease_token: token } : {}) };
    void inspect.run(() => store.inspectDbSchema(params), setSchema);
  };

  const execute = () => {
    if (!profile || leaseMissing) return;
    const params = {
      profile_id: profile.profile_id,
      sql,
      max_rows: MAX_ROWS,
      ...(token ? { lease_token: token } : {}),
      ...(approved && pendingApproval ? { approval_attention_id: pendingApproval.attentionId } : {}),
    };
    setOutcome(null);
    setPendingApproval(null);
    const profileIdAtRun = profile.profile_id;
    void query.run(
      () => store.queryDb(params),
      (result) => {
        setOutcome(result);
        if (result.status === "approval_pending") {
          setPendingApproval({ attentionId: result.attention_id, profileId: profileIdAtRun, sql: params.sql });
        }
      },
    );
  };

  const runQuery = (event: FormEvent) => {
    event.preventDefault();
    execute();
  };

  return (
    <div className="rp-panel" data-db-inspector-panel-root="true">
      <RpcErrorNotice failure={loadFailure} />
      <section className="rp-section" aria-label={t("dbInspector.profiles")}>
        <header className="rp-section-header">
          <h2>{t("dbInspector.profiles")}</h2>
          <button type="button" className="button" aria-expanded={formOpen} onClick={() => setFormOpen(!formOpen)}>
            {formOpen ? t("common.close") : t("dbInspector.add")}
          </button>
        </header>
        {formOpen && <ProfileForm workspaceId={workspaceId} onDone={() => setFormOpen(false)} />}
        {profiles.length === 0 ? (
          <p className="muted">{t("dbInspector.empty")}</p>
        ) : (
          <ul className="rp-tree">
            {profiles.map((item) => (
              <li key={item.profile_id} className="rp-row" data-profile-id={item.profile_id}>
                <label className="rp-row rp-grow">
                  <input
                    type="radio"
                    name={`db-profile-${workspaceId}`}
                    checked={item.profile_id === profile?.profile_id}
                    onChange={() => setProfileId(item.profile_id)}
                  />
                  <span>{item.name}</span>
                  <span className="tag">{t(`dbInspector.engineKind.${item.engine}`)}</span>
                  {item.read_only_mode && <span className="tag accent">{t("dbInspector.readOnly")}</span>}
                  {item.tunnel.kind === "via_ssh_lease" && <span className="tag">{t("dbInspector.tunnelKind.via_ssh_lease")}</span>}
                </label>
                <button
                  type="button"
                  className="icon-button ghost"
                  aria-label={t("dbInspector.delete", { name: item.name })}
                  title={t("dbInspector.delete", { name: item.name })}
                  disabled={remove.pending}
                  onClick={() => void remove.run(() => store.deleteDbProfile(workspaceId, item.profile_id))}
                >
                  <Icon name="trash" />
                </button>
              </li>
            ))}
          </ul>
        )}
        <RpcErrorNotice failure={remove.failure} />
      </section>
      {profile && (
        <>
          {leaseMissing && (
            <p className="rp-banner" role="note">
              {t("dbInspector.leaseRequired")}
            </p>
          )}
          <section className="rp-section" aria-label={t("dbInspector.schema")}>
            <header className="rp-section-header">
              <h2>{t("dbInspector.schema")}</h2>
              <button type="button" className="button" disabled={inspect.pending || leaseMissing} onClick={loadSchema}>
                {t("dbInspector.inspect")}
              </button>
            </header>
            <RpcErrorNotice failure={inspect.failure} />
            {schema && <SchemaTree schema={schema} />}
          </section>
          <form className="rp-section" onSubmit={runQuery} aria-label={t("dbInspector.sql")}>
            <header className="rp-section-header">
              <h2>{t("dbInspector.sql")}</h2>
              {classification && <ClassificationPill classification={classification} />}
            </header>
            <textarea
              className="rp-sql"
              aria-label={t("dbInspector.sql")}
              spellCheck={false}
              value={sql}
              onChange={(e) => setSql(e.target.value)}
            />
            <RpcErrorNotice failure={classifyFailure} />
            <div className="rp-row">
              <button type="submit" className="button primary" disabled={query.pending || leaseMissing || !sql.trim()}>
                {t("dbInspector.run")}
              </button>
            </div>
            <RpcErrorNotice failure={query.failure} />
          </form>
          {outcome && (
            <QueryResult
              outcome={outcome}
              attention={approvalAttention}
              approved={approved}
              rerunDisabled={query.pending || leaseMissing}
              onRerun={execute}
              onOpenInbox={onOpenInbox}
            />
          )}
        </>
      )}
    </div>
  );
}
