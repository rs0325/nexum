import { useMemo, useState, type FormEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { useCore, useCoreState } from "../core-store";
import type { DockPanelRef } from "../views/dockTypes";
import { Icon } from "./icons";
import { PathPickerInput } from "./PathPickerInput";
import { sessionTone } from "./sessionTone";
import { useAction } from "./useAction";

type OpenPanel = (workspaceId: string, ref: DockPanelRef) => void;

function lastSegment(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

function Section({
  title,
  action,
  children,
}: {
  title: string;
  action?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="side-section">
      <header className="side-section-header">
        <h2>{title}</h2>
        {action}
      </header>
      {children}
    </section>
  );
}

function AddToggle({ label, open, onToggle }: { label: string; open: boolean; onToggle: () => void }) {
  return (
    <button
      type="button"
      className="icon-button ghost"
      aria-label={label}
      title={label}
      aria-expanded={open}
      onClick={onToggle}
    >
      <Icon name={open ? "x" : "plus"} />
    </button>
  );
}

function FormError({ error }: { error: string | null }) {
  return error ? (
    <p className="form-error mono" role="alert">
      {error}
    </p>
  ) : null;
}

function WorkspaceSection({ onImport }: { onImport: () => void }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const workspaces = useCoreState((s) => s.workspaces);
  const order = useCoreState((s) => s.workspaceOrder);
  const activeId = useCoreState((s) => s.activeWorkspaceId);
  const [open, setOpen] = useState(false);
  const [path, setPath] = useState("");
  const [name, setName] = useState("");
  const action = useAction();

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const ok = await action.run(() =>
      store.createWorkspace({ root_path: path.trim(), ...(name.trim() ? { name: name.trim() } : {}) }),
    );
    if (ok) {
      setPath("");
      setName("");
      setOpen(false);
    }
  };

  const remove = (workspaceId: string, label: string) => {
    if (window.confirm(t("workspaces.deleteConfirm", { name: label }))) {
      void action.run(() => store.deleteWorkspace(workspaceId));
    }
  };

  return (
    <Section
      title={t("workspaces.title")}
      action={
        <span className="side-section-actions">
          <button
            type="button"
            className="icon-button ghost"
            aria-label={t("sessionImport.open")}
            title={t("sessionImport.open")}
            onClick={onImport}
          >
            <Icon name="import" />
          </button>
          <AddToggle label={t("workspaces.add")} open={open} onToggle={() => setOpen(!open)} />
        </span>
      }
    >
      {open && (
        <form className="side-form" onSubmit={submit}>
          <PathPickerInput
            label={t("workspaces.path")}
            mode="directory"
            required
            value={path}
            placeholder={t("workspaces.pathPlaceholder")}
            onChange={setPath}
          />
          <label>
            <span>
              {t("workspaces.name")} <span className="muted">({t("common.optional")})</span>
            </span>
            <input
              value={name}
              placeholder={path.trim() ? lastSegment(path.trim()) : t("workspaces.namePlaceholder")}
              onChange={(e) => setName(e.target.value)}
            />
          </label>
          <button type="submit" className="button primary" disabled={action.pending || !path.trim()}>
            {t("common.create")}
          </button>
        </form>
      )}
      <FormError error={action.error} />
      {order.length === 0 ? (
        <p className="side-empty">{t("workspaces.empty")}</p>
      ) : (
        <ul className="side-list">
          {order.map((id) => {
            const workspace = workspaces[id];
            return (
              <li key={id} className="side-item" aria-current={id === activeId}>
                <button type="button" className="side-item-main" onClick={() => store.setActiveWorkspace(id)}>
                  <span className="side-item-title">{workspace.name}</span>
                  <span className="side-item-sub mono">{workspace.root_path}</span>
                </button>
                {workspace.is_git_repo && <span className="tag">{t("workspaces.git")}</span>}
                <button
                  type="button"
                  className="icon-button ghost reveal"
                  aria-label={t("workspaces.delete", { name: workspace.name })}
                  title={t("workspaces.delete", { name: workspace.name })}
                  onClick={() => remove(id, workspace.name)}
                >
                  <Icon name="trash" />
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </Section>
  );
}

function WorktreeSection({ workspaceId, onOpen }: { workspaceId: string; onOpen: OpenPanel }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const workspace = useCoreState((s) => s.workspaces[workspaceId]);
  const worktrees = useCoreState((s) => s.worktreesByWorkspace[workspaceId]);
  const [open, setOpen] = useState(false);
  const [branch, setBranch] = useState("");
  const [createBranch, setCreateBranch] = useState(true);
  const action = useAction();

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const ok = await action.run(() =>
      store.createWorktree({ workspace_id: workspaceId, branch: branch.trim(), create_branch: createBranch }),
    );
    if (ok) {
      setBranch("");
      setOpen(false);
    }
  };

  const remove = (path: string) => {
    if (window.confirm(t("worktrees.removeConfirm", { name: lastSegment(path) }))) {
      void action.run(() => store.removeWorktree(workspaceId, path));
    }
  };

  if (!workspace?.is_git_repo) {
    return (
      <Section title={t("worktrees.title")}>
        <p className="side-empty">{t("worktrees.notGit")}</p>
      </Section>
    );
  }

  return (
    <Section
      title={t("worktrees.title")}
      action={<AddToggle label={t("worktrees.add")} open={open} onToggle={() => setOpen(!open)} />}
    >
      {open && (
        <form className="side-form" onSubmit={submit}>
          <label>
            <span>{t("worktrees.branch")}</span>
            <input
              className="mono"
              required
              value={branch}
              placeholder={t("worktrees.branchPlaceholder")}
              onChange={(e) => setBranch(e.target.value)}
            />
          </label>
          <label className="checkbox">
            <input type="checkbox" checked={createBranch} onChange={(e) => setCreateBranch(e.target.checked)} />
            <span>{t("worktrees.createBranch")}</span>
          </label>
          <button type="submit" className="button primary" disabled={action.pending || !branch.trim()}>
            {t("common.create")}
          </button>
        </form>
      )}
      <FormError error={action.error} />
      {!worktrees || worktrees.length === 0 ? (
        <p className="side-empty">{t("worktrees.empty")}</p>
      ) : (
        <ul className="side-list">
          {worktrees.map((worktree) => (
            <li key={worktree.path} className="side-item">
              <span className="side-item-icon">
                <Icon name="branch" />
              </span>
              <button
                type="button"
                className="side-item-main"
                title={t("worktrees.openDiff")}
                onClick={() => onOpen(workspaceId, { kind: "diff", workspaceId, worktreePath: worktree.path })}
              >
                <span className="side-item-title mono">{worktree.branch ?? t("worktrees.detached")}</span>
                <span className="side-item-sub mono">{worktree.path}</span>
              </button>
              {worktree.is_main ? (
                <span className="tag accent">{t("worktrees.main")}</span>
              ) : (
                <button
                  type="button"
                  className="icon-button ghost reveal"
                  aria-label={t("worktrees.remove", { name: lastSegment(worktree.path) })}
                  title={t("worktrees.remove", { name: lastSegment(worktree.path) })}
                  onClick={() => remove(worktree.path)}
                >
                  <Icon name="trash" />
                </button>
              )}
            </li>
          ))}
        </ul>
      )}
    </Section>
  );
}

function SessionSection({
  workspaceId,
  onOpen,
  onImport,
}: {
  workspaceId: string;
  onOpen: OpenPanel;
  onImport: () => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const sessionMap = useCoreState((s) => s.sessions);
  const timelines = useCoreState((s) => s.sessionTurns);
  const attentionItems = useCoreState((s) => s.attentionItems);
  const drivers = useCoreState((s) => s.drivers);
  const worktrees = useCoreState((s) => s.worktreesByWorkspace[workspaceId]);
  const [open, setOpen] = useState(false);
  const [driverId, setDriverId] = useState("");
  const [worktreePath, setWorktreePath] = useState("");
  const [title, setTitle] = useState("");
  const action = useAction();

  const sessions = useMemo(
    () =>
      Object.values(sessionMap)
        .filter((session) => session.workspace_id === workspaceId)
        .sort((a, b) => b.updated_at_ms - a.updated_at_ms),
    [sessionMap, workspaceId],
  );
  const pendingBySession = useMemo(() => {
    const counts = new Map<string, number>();
    for (const item of Object.values(attentionItems)) {
      if (item.status === "pending") counts.set(item.session_id, (counts.get(item.session_id) ?? 0) + 1);
    }
    return counts;
  }, [attentionItems]);
  const driverNames = useMemo(() => new Map(drivers.map((d) => [d.driver_id, d.display_name])), [drivers]);
  const selectedDriver = driverId || drivers.find((d) => d.availability.available)?.driver_id || "";

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    await action.run(async () => {
      const session = await store.createSession({
        workspace_id: workspaceId,
        driver_id: selectedDriver,
        ...(title.trim() ? { title: title.trim() } : {}),
        ...(worktreePath ? { worktree_path: worktreePath } : {}),
      });
      setTitle("");
      setOpen(false);
      onOpen(workspaceId, { kind: "session", sessionId: session.session_id });
    });
  };

  return (
    <Section
      title={t("sessions.title")}
      action={
        <span className="side-section-actions">
          <button
            type="button"
            className="icon-button ghost"
            aria-label={t("sessionImport.open")}
            title={t("sessionImport.open")}
            onClick={onImport}
          >
            <Icon name="import" />
          </button>
          <AddToggle label={t("sessions.add")} open={open} onToggle={() => setOpen(!open)} />
        </span>
      }
    >
      {open && (
        <form className="side-form" onSubmit={submit}>
          {drivers.length === 0 ? (
            <p className="side-empty">{t("sessions.noDrivers")}</p>
          ) : (
            <label>
              <span>{t("sessions.driver")}</span>
              <select value={selectedDriver} onChange={(e) => setDriverId(e.target.value)}>
                {drivers.map((driver) => (
                  <option key={driver.driver_id} value={driver.driver_id} disabled={!driver.availability.available}>
                    {driver.availability.available
                      ? driver.display_name
                      : `${driver.display_name} (${t("sessions.unavailable")})`}
                  </option>
                ))}
              </select>
            </label>
          )}
          {worktrees && worktrees.length > 0 && (
            <label>
              <span>{t("sessions.worktree")}</span>
              <select value={worktreePath} onChange={(e) => setWorktreePath(e.target.value)}>
                <option value="">{t("sessions.worktreeNone")}</option>
                {worktrees.map((worktree) => (
                  <option key={worktree.path} value={worktree.path}>
                    {worktree.branch ?? lastSegment(worktree.path)}
                  </option>
                ))}
              </select>
            </label>
          )}
          <label>
            <span>
              {t("sessions.sessionTitle")} <span className="muted">({t("common.optional")})</span>
            </span>
            <input value={title} placeholder={t("sessions.titlePlaceholder")} onChange={(e) => setTitle(e.target.value)} />
          </label>
          <button type="submit" className="button primary" disabled={action.pending || !selectedDriver}>
            {t("common.create")}
          </button>
        </form>
      )}
      <FormError error={action.error} />
      {sessions.length === 0 ? (
        <p className="side-empty">{t("sessions.empty")}</p>
      ) : (
        <ul className="side-list">
          {sessions.map((session) => {
            const tone = sessionTone(session, timelines[session.session_id]);
            const pending = pendingBySession.get(session.session_id) ?? 0;
            return (
              <li key={session.session_id} className="side-item">
                <button
                  type="button"
                  className="side-item-main"
                  onClick={() => onOpen(workspaceId, { kind: "session", sessionId: session.session_id })}
                >
                  <span className="side-item-title">
                    <span className="tone-dot" data-tone={tone} title={t(`sessionStatus.${tone}`)} />
                    {session.title}
                  </span>
                  <span className="side-item-sub">
                    {driverNames.get(session.driver_id) ?? session.driver_id} · {t(`sessionStatus.${tone}`)}
                  </span>
                </button>
                {pending > 0 && (
                  <span className="count-badge" title={t("sessions.pendingAttention", { count: pending })}>
                    {pending}
                  </span>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </Section>
  );
}

function TerminalSection({ workspaceId, onOpen }: { workspaceId: string; onOpen: OpenPanel }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const ptyMap = useCoreState((s) => s.ptys);
  const action = useAction();
  const ptys = useMemo(
    () =>
      Object.values(ptyMap)
        .filter((pty) => pty.info.workspace_id === workspaceId)
        .sort((a, b) => a.info.created_at_ms - b.info.created_at_ms),
    [ptyMap, workspaceId],
  );

  const create = () =>
    void action.run(async () => {
      const pty = await store.createPty({ workspace_id: workspaceId, cols: 80, rows: 24 });
      onOpen(workspaceId, { kind: "pty", ptyId: pty.pty_id });
    });

  return (
    <Section
      title={t("terminals.title")}
      action={
        <button
          type="button"
          className="icon-button ghost"
          aria-label={t("terminals.new")}
          title={t("terminals.new")}
          disabled={action.pending}
          onClick={create}
        >
          <Icon name="plus" />
        </button>
      }
    >
      <FormError error={action.error} />
      {ptys.length === 0 ? (
        <p className="side-empty">{t("terminals.empty")}</p>
      ) : (
        <ul className="side-list">
          {ptys.map(({ info, exited }) => {
            const name = lastSegment(info.shell);
            return (
              <li key={info.pty_id} className="side-item">
                <button type="button" className="side-item-main" onClick={() => onOpen(workspaceId, { kind: "pty", ptyId: info.pty_id })}>
                  <span className="side-item-title">
                    <span className="tone-dot" data-tone={exited ? "stopped" : "running"} />
                    <span className="mono">{name}</span>
                  </span>
                  <span className="side-item-sub mono">
                    {info.cwd} · {t(exited ? "terminals.exited" : "terminals.alive")}
                  </span>
                </button>
                {!exited && (
                  <button
                    type="button"
                    className="icon-button ghost reveal"
                    aria-label={t("terminals.kill", { name })}
                    title={t("terminals.kill", { name })}
                    onClick={() => void action.run(() => store.killPty(info.pty_id))}
                  >
                    <Icon name="stop" />
                  </button>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </Section>
  );
}

function SearchSection({ onOpen }: { onOpen: OpenPanel }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const results = useCoreState((s) => s.searchResults);
  const searchedQuery = useCoreState((s) => s.searchQuery);
  const [query, setQuery] = useState("");
  const action = useAction();

  const submit = (event: FormEvent) => {
    event.preventDefault();
    void action.run(() => store.search(query));
  };

  return (
    <Section title={t("search.title")}>
      <form className="search-form" role="search" onSubmit={submit}>
        <input
          type="search"
          value={query}
          aria-label={t("search.placeholder")}
          placeholder={t("search.placeholder")}
          onChange={(e) => setQuery(e.target.value)}
        />
        <button
          type="submit"
          className="icon-button"
          aria-label={t("search.submit")}
          title={t("search.submit")}
          disabled={action.pending}
        >
          <Icon name="search" />
        </button>
      </form>
      <FormError error={action.error} />
      {searchedQuery && results.length === 0 && <p className="side-empty">{t("search.empty")}</p>}
      {results.length > 0 && (
        <ul className="side-list">
          {results.map((hit) => (
            <li key={`${hit.session_id}:${hit.seq_id}`} className="side-item">
              <button
                type="button"
                className="side-item-main"
                onClick={() => {
                  store.setActiveWorkspace(hit.workspace_id);
                  onOpen(hit.workspace_id, { kind: "session", sessionId: hit.session_id });
                }}
              >
                <span className="side-item-title">{hit.session_title}</span>
                <span className="side-item-snippet">{hit.snippet}</span>
              </button>
            </li>
          ))}
        </ul>
      )}
    </Section>
  );
}

/** リース監視・SFTP・対象 DB の各パネルを Dock に開く。パネル本体は Dock 側で遅延ロードする。 */
function RemoteSection({ workspaceId, onOpen }: { workspaceId: string; onOpen: OpenPanel }) {
  const { t } = useTranslation();
  const entries = [
    { icon: "server", label: t("leases.title"), ref: { kind: "lease-monitor" } },
    { icon: "folder", label: t("sftp.title"), ref: { kind: "sftp" } },
    { icon: "database", label: t("dbInspector.title"), ref: { kind: "db-inspector" } },
  ] as const;
  return (
    <Section title={t("remotes.title")}>
      <ul className="side-list">
        {entries.map((entry) => (
          <li key={entry.ref.kind} className="side-item">
            <span className="side-item-icon">
              <Icon name={entry.icon} />
            </span>
            <button type="button" className="side-item-main" onClick={() => onOpen(workspaceId, entry.ref)}>
              <span className="side-item-title">{entry.label}</span>
            </button>
          </li>
        ))}
      </ul>
    </Section>
  );
}

/** ワークスペース・worktree・セッション・ターミナル・リモート・検索をまとめた左サイドバー。 */
export function Sidebar({ onOpen, onImport }: { onOpen: OpenPanel; onImport: () => void }) {
  const activeId = useCoreState((s) => s.activeWorkspaceId);
  return (
    <aside className="sidebar">
      <WorkspaceSection onImport={onImport} />
      {activeId && (
        <>
          <WorktreeSection key={`worktrees:${activeId}`} workspaceId={activeId} onOpen={onOpen} />
          <SessionSection key={`sessions:${activeId}`} workspaceId={activeId} onOpen={onOpen} onImport={onImport} />
          <TerminalSection key={`terminals:${activeId}`} workspaceId={activeId} onOpen={onOpen} />
          <RemoteSection workspaceId={activeId} onOpen={onOpen} />
        </>
      )}
      <SearchSection onOpen={onOpen} />
    </aside>
  );
}
