import type { LeaseRecord, SftpEntry } from "@nexum/rpc-types";
import { useEffect, useMemo, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { isLeaseEnded, isLeaseHeld, leaseToken, useCore, useCoreState } from "../core-store";
import { formatBytes, formatTime, rpcErrorCode, RpcErrorNotice, useLatestRequest, useVisibleTargets } from "./remoteShared";

/** `sftp.read_file` / `sftp.write_file` の 1 回あたりの上限。 */
export const SFTP_MAX_FILE_BYTES = 4 * 1024 * 1024;

function decodeBase64(base64: string): string {
  return new TextDecoder().decode(Uint8Array.from(atob(base64), (c) => c.charCodeAt(0)));
}

function encodeBase64(bytes: Uint8Array): string {
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(binary);
}

/** ディレクトリ直下の 1 エントリ名として使える名前か。区切り文字・NUL・`.`・`..` は不可。 */
export function isEntryName(name: string): boolean {
  return name !== "" && name !== "." && name !== ".." && !/[/\\\0]/.test(name);
}

function joinPath(dir: string, name: string): string {
  return `${dir.replace(/\/+/g, "/").replace(/\/$/, "")}/${name}`;
}

function crumbs(dir: string): { label: string; path: string }[] {
  const absolute = dir.startsWith("/");
  const parts = dir.split("/").filter(Boolean);
  const items = parts.map((part, i) => ({ label: part, path: `${absolute ? "/" : ""}${parts.slice(0, i + 1).join("/")}` }));
  return absolute ? [{ label: "/", path: "/" }, ...items] : items;
}

function sortEntries(entries: SftpEntry[]): SftpEntry[] {
  return [...entries].sort(
    (a, b) => Number(b.kind === "directory") - Number(a.kind === "directory") || a.name.localeCompare(b.name),
  );
}

function leaseParams(lease: LeaseRecord) {
  return {
    target_id: lease.key.target_id,
    os_user: lease.key.os_user,
    scope: lease.key.scope,
    lease_token: leaseToken(lease),
  };
}

interface OpenFile {
  path: string;
  size: number;
  tooLarge: boolean;
  content: string;
  original: string;
}

function EntryRow({
  entry,
  disabled,
  busy,
  onOpen,
  onRename,
  onRemove,
}: {
  entry: SftpEntry;
  disabled: boolean;
  busy: boolean;
  onOpen: () => void;
  onRename: (name: string) => void;
  onRemove: () => void;
}) {
  const { t } = useTranslation();
  const [renaming, setRenaming] = useState<string | null>(null);
  const [invalid, setInvalid] = useState(false);
  const [confirming, setConfirming] = useState(false);
  return (
    <tr data-entry={entry.name}>
      <td>
        {renaming === null ? (
          <button type="button" className="rp-link mono" disabled={disabled} onClick={onOpen}>
            {entry.kind === "directory" ? `${entry.name}/` : entry.name}
          </button>
        ) : (
          <form
            className="rp-row"
            onSubmit={(e) => {
              e.preventDefault();
              if (disabled) return;
              const name = renaming.trim();
              if (name !== entry.name) {
                if (!isEntryName(name)) {
                  setInvalid(true);
                  return;
                }
                onRename(name);
              }
              setRenaming(null);
            }}
          >
            <input
              className="mono"
              aria-label={t("sftp.newName")}
              value={renaming}
              onChange={(e) => {
                setRenaming(e.target.value);
                setInvalid(false);
              }}
            />
            <button type="submit" className="button" disabled={disabled || busy}>
              {t("sftp.rename")}
            </button>
            {invalid && (
              <span className="rp-error" role="alert">
                {t("sftp.invalidName")}
              </span>
            )}
          </form>
        )}
      </td>
      <td className="mono">{entry.kind === "directory" ? "" : formatBytes(entry.size_bytes)}</td>
      <td className="mono">{formatTime(entry.modified_at_ms)}</td>
      <td>
        <div className="rp-row">
          <button type="button" className="button" disabled={disabled || busy} onClick={() => setRenaming(entry.name)}>
            {t("sftp.rename")}
          </button>
          {confirming ? (
            <button
              type="button"
              className="button danger"
              disabled={disabled || busy}
              onClick={() => {
                setConfirming(false);
                onRemove();
              }}
            >
              {t("sftp.confirmRemove")}
            </button>
          ) : (
            <button
              type="button"
              className="icon-button ghost"
              aria-label={t("sftp.remove", { name: entry.name })}
              title={t("sftp.remove", { name: entry.name })}
              disabled={disabled || busy}
              onClick={() => setConfirming(true)}
            >
              <Icon name="trash" />
            </button>
          )}
        </div>
      </td>
    </tr>
  );
}

/**
 * 保持中の SSH リースで SFTP を操作するファイルエクスプローラ。
 *
 * すべての操作に `LeaseToken` を添え、`LeaseFencingRejected` を受けるか選択中リースが終了したら
 * 警告を出して編集を止める。リースが無ければ `lease.acquire` で取得できる。
 */
export default function SftpExplorerPanel({
  workspaceId,
  targetId: initialTargetId,
  leaseId: initialLeaseId,
}: {
  workspaceId: string;
  targetId?: string;
  leaseId?: string;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const targets = useVisibleTargets(workspaceId);
  const leases = useCoreState((s) => s.leases);
  const [targetId, setTargetId] = useState(initialTargetId ?? "");
  const [leaseId, setLeaseId] = useState(initialLeaseId ?? "");
  const [dir, setDir] = useState<string | null>(null);
  const [entries, setEntries] = useState<SftpEntry[]>([]);
  const [file, setFile] = useState<OpenFile | null>(null);
  const [saveTooLarge, setSaveTooLarge] = useState(false);
  const [folderName, setFolderName] = useState("");
  const [folderInvalid, setFolderInvalid] = useState(false);
  const [loadFailure, setLoadFailure] = useState<unknown>(null);
  // 一覧・読込・変更・取得はそれぞれ最新要求だけを反映し、リースやターゲットの切替で古い応答を捨てる。
  const dirRequest = useLatestRequest();
  const fileRequest = useLatestRequest();
  const mutation = useLatestRequest();
  const acquire = useLatestRequest();

  useEffect(() => {
    setLoadFailure(null);
    Promise.all([store.loadRemoteTargets(workspaceId), store.loadLeases()]).catch(setLoadFailure);
  }, [store, workspaceId]);

  const effectiveTargetId = targetId || targets[0]?.target_id || "";
  const target = targets.find((item) => item.target_id === effectiveTargetId);
  const candidates = useMemo(
    () => leases.filter((lease) => lease.key.target_id === effectiveTargetId && isLeaseHeld(lease)),
    [leases, effectiveTargetId],
  );
  const lease = leases.find((item) => item.lease_id === leaseId);
  const autoLeaseId = !leaseId ? candidates[0]?.lease_id : undefined;
  // 自動選択したリースも固定し、終了後に別のリースへ黙って切り替えず警告を出す。
  useEffect(() => {
    if (autoLeaseId) setLeaseId(autoLeaseId);
  }, [autoLeaseId]);
  const fencedError = [dirRequest, fileRequest, mutation].some(
    (request) => rpcErrorCode(request.failure) === "lease_fencing_rejected",
  );
  const fenced = fencedError || (lease !== undefined && isLeaseEnded(lease));
  const usable = lease !== undefined && isLeaseHeld(lease) && !fenced;

  useEffect(() => {
    acquire.reset();
  }, [effectiveTargetId]);

  useEffect(() => {
    dirRequest.reset();
    fileRequest.reset();
    mutation.reset();
    setDir(null);
    setEntries([]);
    setFile(null);
    setSaveTooLarge(false);
    setFolderInvalid(false);
  }, [lease?.lease_id]);

  const listDir = (path: string) => {
    if (!usable || !lease) return;
    const params = { ...leaseParams(lease), path };
    void dirRequest.run(
      () => store.sftpListDir(params),
      (result) => {
        setDir(result.path);
        setEntries(sortEntries(result.entries));
      },
    );
  };

  useEffect(() => {
    if (usable && dir === null) listDir(".");
  }, [usable, dir, lease?.lease_id]);

  const openFile = (entry: SftpEntry) => {
    if (!usable || !lease) return;
    setSaveTooLarge(false);
    if (entry.size_bytes > SFTP_MAX_FILE_BYTES) {
      fileRequest.reset();
      setFile({ path: entry.path, size: entry.size_bytes, tooLarge: true, content: "", original: "" });
      return;
    }
    const params = { ...leaseParams(lease), path: entry.path, max_bytes: SFTP_MAX_FILE_BYTES };
    void fileRequest.run(
      () => store.sftpReadFile(params),
      (result) => {
        const content = decodeBase64(result.content_base64);
        setFile({ path: result.path, size: result.total_size_bytes, tooLarge: !result.eof, content, original: content });
      },
    );
  };

  const save = () => {
    if (!usable || !lease || !file) return;
    const savedPath = file.path;
    const savedContent = file.content;
    const bytes = new TextEncoder().encode(savedContent);
    if (bytes.length > SFTP_MAX_FILE_BYTES) {
      setSaveTooLarge(true);
      return;
    }
    const params = { ...leaseParams(lease), path: savedPath, content_base64: encodeBase64(bytes), create_parents: false, atomic: true };
    // 保存中に追記された内容は未保存のまま残すため、送信した内容だけを保存済みとして記録する。
    void mutation.run(
      () => store.sftpWriteFile(params),
      () =>
        setFile((current) =>
          current && current.path === savedPath ? { ...current, original: savedContent, size: bytes.length } : current,
        ),
    );
  };

  /** 変更系の操作を行い、成功したら `after` を実行して表示中のディレクトリを取り直す。 */
  const mutate = (request: (params: ReturnType<typeof leaseParams>) => Promise<unknown>, after?: () => void) => {
    if (!usable || !lease || dir === null) return;
    const params = leaseParams(lease);
    const current = dir;
    void mutation.run(
      () => request(params),
      () => {
        after?.();
        listDir(current);
      },
    );
  };

  const mkdir = (event: FormEvent) => {
    event.preventDefault();
    const name = folderName.trim();
    if (dir === null) return;
    if (!isEntryName(name)) {
      setFolderInvalid(true);
      return;
    }
    const path = joinPath(dir, name);
    mutate(
      (params) => store.sftpMkdir({ ...params, path, recursive: false }),
      () => setFolderName(""),
    );
  };

  const acquireLease = () => {
    if (!target) return;
    const params = { target_id: target.target_id, workspace_id: workspaceId, holder_label: t("sftp.holderLabel") };
    void acquire.run(
      () => store.acquireLease(params),
      (result) => setLeaseId(result.lease.lease_id),
    );
  };

  return (
    <div className="rp-panel" data-sftp-explorer-panel-root="true">
      <RpcErrorNotice failure={loadFailure} />
      <div className="rp-toolbar">
        <label className="rp-row">
          <span>{t("sftp.target")}</span>
          <select
            value={effectiveTargetId}
            onChange={(e) => {
              setTargetId(e.target.value);
              setLeaseId("");
            }}
          >
            {targets.length === 0 && <option value="">{t("remotes.empty")}</option>}
            {targets.map((item) => (
              <option key={item.target_id} value={item.target_id}>
                {item.name}
              </option>
            ))}
          </select>
        </label>
        <label className="rp-row">
          <span>{t("sftp.lease")}</span>
          <select value={lease?.lease_id ?? ""} onChange={(e) => setLeaseId(e.target.value)}>
            <option value="">{t("sftp.noLease")}</option>
            {lease && !candidates.includes(lease) && <option value={lease.lease_id}>{lease.holder_label}</option>}
            {candidates.map((item) => (
              <option key={item.lease_id} value={item.lease_id}>
                {`${item.holder_label} · ${item.key.os_user} [${item.key.scope}] · epoch ${item.lease_epoch}`}
              </option>
            ))}
          </select>
        </label>
        <button type="button" className="button" disabled={!target || acquire.pending || usable} onClick={acquireLease}>
          {t("leases.acquire")}
        </button>
        {dir !== null && (
          <button
            type="button"
            className="icon-button"
            aria-label={t("sftp.refresh")}
            title={t("sftp.refresh")}
            disabled={!usable}
            onClick={() => listDir(dir)}
          >
            <Icon name="refresh" />
          </button>
        )}
      </div>
      <RpcErrorNotice failure={acquire.failure} />
      {fenced && (
        <p className="rp-banner" data-tone="error" role="alert" data-fenced="true">
          {t("sftp.fenced")}
        </p>
      )}
      {lease?.state === "queued" && (
        <p className="rp-banner" role="status">
          {t("leases.acquireQueued", { position: lease.queue_position ?? "?" })}
        </p>
      )}
      <RpcErrorNotice failure={dirRequest.failure} />
      <RpcErrorNotice failure={fileRequest.failure} />
      <RpcErrorNotice failure={mutation.failure} />
      {dir !== null && (
        <section className="rp-section" aria-label={t("sftp.title")}>
          <nav className="rp-breadcrumb mono" aria-label={t("sftp.path")}>
            {crumbs(dir).map((crumb) => (
              <button key={crumb.path} type="button" className="rp-link" disabled={!usable} onClick={() => listDir(crumb.path)}>
                {crumb.label === "/" ? "/" : `${crumb.label}/`}
              </button>
            ))}
          </nav>
          <form className="rp-row" onSubmit={mkdir}>
            <input
              className="mono"
              aria-label={t("sftp.newFolder")}
              placeholder={t("sftp.newFolder")}
              value={folderName}
              onChange={(e) => {
                setFolderName(e.target.value);
                setFolderInvalid(false);
              }}
            />
            <button type="submit" className="button" disabled={!usable || mutation.pending || !folderName.trim()}>
              {t("sftp.mkdir")}
            </button>
            {folderInvalid && (
              <span className="rp-error" role="alert">
                {t("sftp.invalidName")}
              </span>
            )}
          </form>
          {entries.length === 0 ? (
            <p className="muted">{t("sftp.empty")}</p>
          ) : (
            <div className="rp-scroll">
              <table className="rp-table">
                <thead>
                  <tr>
                    <th>{t("sftp.name")}</th>
                    <th>{t("sftp.size")}</th>
                    <th>{t("sftp.modified")}</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  {entries.map((entry) => (
                    <EntryRow
                      key={entry.path}
                      entry={entry}
                      disabled={!usable}
                      busy={mutation.pending}
                      onOpen={() => (entry.kind === "directory" ? listDir(entry.path) : openFile(entry))}
                      onRename={(name) =>
                        mutate((params) => store.sftpRename({ ...params, from_path: entry.path, to_path: joinPath(dir, name) }))
                      }
                      onRemove={() =>
                        mutate(
                          (params) => store.sftpRemove({ ...params, path: entry.path, recursive: entry.kind === "directory" }),
                          () => setFile((current) => (current?.path === entry.path ? null : current)),
                        )
                      }
                    />
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </section>
      )}
      {file && (
        <section className="rp-section" aria-label={file.path}>
          <header className="rp-section-header">
            <span className="mono rp-grow">
              {file.path} ({formatBytes(file.size)}){file.content !== file.original && ` · ${t("sftp.dirty")}`}
            </span>
            <button
              type="button"
              className="button primary"
              disabled={!usable || file.tooLarge || mutation.pending || file.content === file.original}
              onClick={save}
            >
              {t("sftp.save")}
            </button>
            <button type="button" className="icon-button ghost" aria-label={t("common.close")} onClick={() => setFile(null)}>
              <Icon name="x" />
            </button>
          </header>
          {file.tooLarge ? (
            <p className="rp-banner" role="alert">
              {t("sftp.tooLarge", { limit: formatBytes(SFTP_MAX_FILE_BYTES) })}
            </p>
          ) : (
            <>
              {saveTooLarge && (
                <p className="rp-banner" data-tone="error" role="alert">
                  {t("sftp.saveTooLarge", { limit: formatBytes(SFTP_MAX_FILE_BYTES) })}
                </p>
              )}
              <textarea
                className="rp-editor"
                aria-label={t("sftp.editor")}
                spellCheck={false}
                readOnly={!usable}
                value={file.content}
                onChange={(e) => {
                  const content = e.target.value;
                  setSaveTooLarge(false);
                  setFile((current) => current && { ...current, content });
                }}
              />
            </>
          )}
        </section>
      )}
    </div>
  );
}
