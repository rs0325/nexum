import "./resource-monitor.css";
import type {
  ProcessResourceEntry,
  SystemProcessTerminateResult,
  SystemResourcesSnapshotResult,
} from "@nexum/rpc-types";
import brand from "virtual:nexum-brand";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { useCore } from "../core-store";
import { FailureNotice, Modal } from "../views/RemotePwaShared";
import { Icon } from "./icons";
import { useAction } from "./useAction";

/** 自動更新の間隔。前回の取得完了から次回の取得までの待ち時間。 */
export const POLL_INTERVAL_MS = 2_000;

type SortMode = "cpu" | "memory" | "processes" | "name";
const SORT_MODES: SortMode[] = ["cpu", "memory", "processes", "name"];

interface GroupView {
  key: string;
  name: string;
  owner: string;
  cpu: number;
  memory: number;
  count: number;
  processes: ProcessResourceEntry[];
  haystack: string;
}

interface VisibleGroup<T extends GroupView> {
  group: T;
  matchedPids: Set<number> | null;
}

interface SessionView extends GroupView {
  data: SystemResourcesSnapshotResult["sessions"][number];
}

interface PtyView extends GroupView {
  data: SystemResourcesSnapshotResult["ptys"][number];
}

interface TerminateTarget {
  process: ProcessResourceEntry;
  owner: string;
}

export function formatMemory(bytes: number): string {
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return unit === 0 ? `${value} B` : `${value.toFixed(1)} ${units[unit]}`;
}

export function formatDuration(totalSecs: number): string {
  const secs = Math.max(0, Math.floor(totalSecs));
  const days = Math.floor(secs / 86_400);
  const clock = [Math.floor(secs / 3600) % 24, Math.floor(secs / 60) % 60, secs % 60]
    .map((n) => String(n).padStart(2, "0"))
    .join(":");
  return days > 0 ? `${days}d ${clock}` : clock;
}

const percent = (value: number) => `${value.toFixed(1)}%`;

function compareGroups(mode: SortMode) {
  return (a: GroupView, b: GroupView) => {
    const byName = a.name.localeCompare(b.name);
    switch (mode) {
      case "cpu":
        return b.cpu - a.cpu || b.memory - a.memory || byName;
      case "memory":
        return b.memory - a.memory || b.cpu - a.cpu || byName;
      case "processes":
        return b.count - a.count || b.cpu - a.cpu || byName;
      case "name":
        return byName;
    }
  };
}

/** 親グループ情報か子プロセス情報に一致するグループを残す。子プロセスで一致したものは一致 PID を返す。 */
function filterGroups<T extends GroupView>(groups: T[], query: string, mode: SortMode): VisibleGroup<T>[] {
  const sorted = [...groups].sort(compareGroups(mode));
  if (!query) return sorted.map((group) => ({ group, matchedPids: null }));
  return sorted.flatMap<VisibleGroup<T>>((group) => {
    const matched = new Set(
      group.processes
        .filter((p) =>
          [String(p.pid), p.ppid === undefined ? "" : String(p.ppid), p.name, p.command_line].some((field) =>
            field.toLowerCase().includes(query),
          ),
        )
        .map((p) => p.pid),
    );
    if (matched.size > 0) return [{ group, matchedPids: matched }];
    return group.haystack.includes(query) ? [{ group, matchedPids: null }] : [];
  });
}

function Meter({ value }: { value: number }) {
  return (
    <span className="rm-meter" aria-hidden="true">
      <span style={{ width: `${Math.min(100, Math.max(0, value))}%` }} />
    </span>
  );
}

function SummaryCard({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="rm-card">
      <h3>{title}</h3>
      <dl>{children}</dl>
    </section>
  );
}

function Metric({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="rm-metric">
      <dt>{label}</dt>
      <dd className="mono">{children}</dd>
    </div>
  );
}

function ProcessTable({
  processes,
  matchedPids,
  onTerminate,
}: {
  processes: ProcessResourceEntry[];
  matchedPids: Set<number> | null;
  onTerminate: (process: ProcessResourceEntry) => void;
}) {
  const { t } = useTranslation();
  return (
    <table className="rm-processes">
      <thead>
        <tr>
          <th scope="col">{t("resourceMonitor.colPid")}</th>
          <th scope="col">{t("resourceMonitor.colPpid")}</th>
          <th scope="col">{t("resourceMonitor.colName")}</th>
          <th scope="col">{t("resourceMonitor.colCpu")}</th>
          <th scope="col">{t("resourceMonitor.colMemory")}</th>
          <th scope="col">{t("resourceMonitor.colUptime")}</th>
          <th scope="col">{t("resourceMonitor.colCommand")}</th>
          <th scope="col">{t("resourceMonitor.colAction")}</th>
        </tr>
      </thead>
      <tbody>
        {processes.map((p) => (
          <tr key={p.pid} data-match={matchedPids?.has(p.pid) === true}>
            <td className="mono rm-pid" data-label={t("resourceMonitor.colPid")}>
              {p.pid}
            </td>
            <td className="mono rm-ppid" data-label={t("resourceMonitor.colPpid")}>
              {p.ppid ?? "—"}
            </td>
            <td className="rm-name" style={{ paddingInlineStart: `calc(${p.depth} * 14px + var(--nx-space-2))` }}>
              {p.depth > 0 && (
                <span className="rm-branch" aria-hidden="true">
                  └
                </span>
              )}
              {p.name}
            </td>
            <td className="mono rm-cpu" data-label={t("resourceMonitor.colCpu")}>
              {percent(p.cpu_percent)}
            </td>
            <td className="mono rm-mem" data-label={t("resourceMonitor.colMemory")}>
              {formatMemory(p.memory_bytes)}
            </td>
            <td className="mono rm-uptime" data-label={t("resourceMonitor.colUptime")}>
              {formatDuration(p.uptime_secs)}
            </td>
            <td className="mono rm-command" title={p.command_line}>
              {p.command_line}
            </td>
            <td className="rm-action">
              <button
                type="button"
                className="button danger"
                aria-label={`${t("resourceMonitor.terminate")} ${p.name} (PID ${p.pid})`}
                onClick={() => onTerminate(p)}
              >
                {t("resourceMonitor.terminate")}
              </button>
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

function GroupRow({
  group,
  matchedPids,
  open,
  onToggle,
  tags,
  hint,
  onTerminate,
}: {
  group: GroupView;
  matchedPids: Set<number> | null;
  open: boolean;
  onToggle: () => void;
  tags: ReactNode;
  hint?: ReactNode;
  onTerminate: (target: TerminateTarget) => void;
}) {
  const { t } = useTranslation();
  return (
    <li className="rm-group" data-match={matchedPids !== null}>
      <button type="button" className="rm-group-header" aria-expanded={open} onClick={onToggle}>
        <span className="rm-chevron" aria-hidden="true">
          {open ? "▾" : "▸"}
        </span>
        <span className="rm-group-title">
          <strong>{group.name}</strong>
          <span className="rm-tags">{tags}</span>
        </span>
        <span className="rm-group-metrics mono">
          <span>{percent(group.cpu)}</span>
          <span>{formatMemory(group.memory)}</span>
          <span>{t("resourceMonitor.processCount", { count: group.count })}</span>
        </span>
      </button>
      {open && (
        <div className="rm-group-body">
          {hint}
          {group.processes.length === 0 ? (
            <p className="muted">{t("resourceMonitor.noSubprocesses")}</p>
          ) : (
            <ProcessTable
              processes={group.processes}
              matchedPids={matchedPids}
              onTerminate={(process) => onTerminate({ process, owner: group.owner })}
            />
          )}
        </div>
      )}
    </li>
  );
}

function ConfirmTerminate({
  target,
  onCancel,
  onTerminated,
}: {
  target: TerminateTarget;
  onCancel: () => void;
  onTerminated: (result: SystemProcessTerminateResult) => void;
}) {
  const { t } = useTranslation();
  const { connection } = useCore();
  const action = useAction();
  const [force, setForce] = useState(false);
  const { process } = target;
  const titleId = `rm-confirm-${process.pid}`;
  const execute = () =>
    action.run(async () => {
      const result = await connection.callRpc("system.process.terminate", force ? { pid: process.pid, force } : { pid: process.pid });
      onTerminated(result);
    });
  return (
    <div className="rm-confirm" role="alertdialog" aria-modal="false" aria-labelledby={titleId}>
      <h3 id={titleId}>{t("resourceMonitor.confirmTitle", { name: process.name, pid: process.pid })}</h3>
      <p>{t("resourceMonitor.confirmBody", { owner: target.owner })}</p>
      <code className="rm-confirm-command">{process.command_line}</code>
      <p className="muted">{t("resourceMonitor.terminateBehavior")}</p>
      <label className="rpwa-check">
        <input type="checkbox" checked={force} onChange={(e) => setForce(e.target.checked)} />
        {t("resourceMonitor.forceImmediate")}
      </label>
      {action.failure !== null && <FailureNotice failure={action.failure} />}
      <div className="rm-confirm-actions">
        <button type="button" className="button" onClick={onCancel} disabled={action.pending}>
          {t("resourceMonitor.cancel")}
        </button>
        <button type="button" className="button danger" onClick={() => void execute()} disabled={action.pending}>
          {action.pending ? t("resourceMonitor.terminating") : t("resourceMonitor.confirmExecute")}
        </button>
      </div>
    </div>
  );
}

/**
 * エージェントセッション・PTY 別のプロセスツリーとリソース使用量を表示するタスクマネージャー。
 *
 * 取得完了から {@link POLL_INTERVAL_MS} 後に次回を予約する直列ポーリングで更新し、
 * タブが非表示の間は休止して復帰時に即時取得する。自動更新の停止は次回の予約だけを止め、実行中の取得結果は反映する。
 * アンマウントで予約と未完了の結果を破棄する。
 */
export default function ResourceMonitorModal({ onClose }: { onClose: () => void }) {
  const { t, i18n } = useTranslation();
  const { connection } = useCore();
  const [snapshot, setSnapshot] = useState<SystemResourcesSnapshotResult | null>(null);
  const [failure, setFailure] = useState<unknown>(null);
  const [autoRefresh, setAutoRefresh] = useState(true);
  const autoRefreshRef = useRef(autoRefresh);
  const [hidden, setHidden] = useState(() => document.visibilityState === "hidden");
  const [tick, setTick] = useState(0);
  const fetchedTick = useRef(-1);
  const [query, setQuery] = useState("");
  const [sort, setSort] = useState<SortMode>("cpu");
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set());
  const [terminateTarget, setTerminateTarget] = useState<TerminateTarget | null>(null);
  const [notice, setNotice] = useState<SystemProcessTerminateResult | null>(null);
  const active = autoRefresh && !hidden;

  useEffect(() => {
    const onVisibility = () => setHidden(document.visibilityState === "hidden");
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, []);

  useEffect(() => {
    if (hidden || (!autoRefreshRef.current && fetchedTick.current === tick)) return;
    fetchedTick.current = tick;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const load = async () => {
      try {
        const result = await connection.callRpc("system.resources.snapshot", {});
        if (cancelled) return;
        setSnapshot(result);
        setFailure(null);
      } catch (err) {
        if (cancelled) return;
        setFailure(err);
      }
      if (!autoRefreshRef.current) return;
      timer = setTimeout(() => {
        if (autoRefreshRef.current) void load();
      }, POLL_INTERVAL_MS);
    };
    void load();
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [connection, hidden, tick]);

  const changeAutoRefresh = (on: boolean) => {
    autoRefreshRef.current = on;
    setAutoRefresh(on);
    if (on) setTick((n) => n + 1);
  };

  const daemonLabel = brand.daemonName;
  const sessions = useMemo<SessionView[]>(
    () =>
      (snapshot?.sessions ?? []).map((s) => ({
        key: `session:${s.session_id}`,
        name: s.session_title,
        owner: `${s.session_title} (${s.driver_id})`,
        cpu: s.total_cpu_percent,
        memory: s.total_memory_bytes,
        count: s.process_count,
        processes: s.processes,
        haystack: [s.session_title, s.workspace_name, s.driver_id].join("\n").toLowerCase(),
        data: s,
      })),
    [snapshot],
  );
  const ptys = useMemo<PtyView[]>(
    () =>
      (snapshot?.ptys ?? []).map((p) => ({
        key: `pty:${p.pty_id}`,
        name: p.shell,
        owner: `${p.shell} (${p.pty_id})`,
        cpu: p.total_cpu_percent,
        memory: p.total_memory_bytes,
        count: p.process_count,
        processes: p.processes,
        haystack: [p.pty_id, p.shell, p.cwd, p.workspace_name].join("\n").toLowerCase(),
        data: p,
      })),
    [snapshot],
  );
  const normalized = query.trim().toLowerCase();
  const visibleSessions = useMemo(() => filterGroups(sessions, normalized, sort), [sessions, normalized, sort]);
  const visiblePtys = useMemo(() => filterGroups(ptys, normalized, sort), [ptys, normalized, sort]);

  const toggle = (key: string) =>
    setExpanded((prev) => {
      const next = new Set(prev);
      if (!next.delete(key)) next.add(key);
      return next;
    });
  const isOpen = (key: string, matchedPids: Set<number> | null) => expanded.has(key) || matchedPids !== null;

  const groups = [...sessions, ...ptys];
  const agentsCpu = groups.reduce((sum, g) => sum + g.cpu, 0);
  const agentsMemory = groups.reduce((sum, g) => sum + g.memory, 0);
  const agentsProcesses = groups.reduce((sum, g) => sum + g.count, 0);
  const noMatch = normalized !== "" && visibleSessions.length === 0 && visiblePtys.length === 0;

  return (
    <Modal title={t("resourceMonitor.title")} onClose={onClose}>
      <div className="resource-monitor" data-resource-monitor-root="">
        {snapshot === null ? (
          failure === null && <p className="rm-loading muted">{t("resourceMonitor.loading")}</p>
        ) : (
          <div className="rm-summary">
            <SummaryCard title={t("resourceMonitor.summarySystem", { cores: snapshot.system.logical_cpu_count })}>
              <Metric label={t("resourceMonitor.cpu")}>
                {percent(snapshot.system.total_cpu_percent)}
                <Meter value={snapshot.system.total_cpu_percent} />
              </Metric>
              <Metric label={t("resourceMonitor.memory")}>
                {formatMemory(snapshot.system.used_memory_bytes)} / {formatMemory(snapshot.system.total_memory_bytes)}
                <Meter
                  value={
                    snapshot.system.total_memory_bytes > 0
                      ? (snapshot.system.used_memory_bytes / snapshot.system.total_memory_bytes) * 100
                      : 0
                  }
                />
              </Metric>
            </SummaryCard>
            <SummaryCard title={t("resourceMonitor.summaryDaemon", { daemon: daemonLabel, pid: snapshot.daemon.pid })}>
              <Metric label={t("resourceMonitor.cpu")}>{percent(snapshot.daemon.cpu_percent)}</Metric>
              <Metric label={t("resourceMonitor.memory")}>{formatMemory(snapshot.daemon.memory_bytes)}</Metric>
              <Metric label={t("resourceMonitor.uptime")}>{formatDuration(snapshot.daemon.uptime_ms / 1000)}</Metric>
            </SummaryCard>
            <SummaryCard title={t("resourceMonitor.summaryAgents")}>
              <Metric label={t("resourceMonitor.cpu")}>{percent(agentsCpu)}</Metric>
              <Metric label={t("resourceMonitor.memory")}>{formatMemory(agentsMemory)}</Metric>
              <Metric label={t("resourceMonitor.colName")}>
                {t("resourceMonitor.summaryCounts", { groups: groups.length, processes: agentsProcesses })}
              </Metric>
            </SummaryCard>
          </div>
        )}

        <div className="rm-toolbar">
          <label className="rm-search">
            <Icon name="search" />
            <input
              type="search"
              value={query}
              placeholder={t("resourceMonitor.searchPlaceholder")}
              aria-label={t("resourceMonitor.searchPlaceholder")}
              onChange={(e) => setQuery(e.target.value)}
            />
          </label>
          <label className="rm-sort">
            {t("resourceMonitor.sortLabel")}
            <select value={sort} onChange={(e) => setSort(e.target.value as SortMode)}>
              {SORT_MODES.map((mode) => (
                <option key={mode} value={mode}>
                  {t(`resourceMonitor.sort.${mode}`)}
                </option>
              ))}
            </select>
          </label>
          <label className="rpwa-check rm-auto">
            <input type="checkbox" checked={autoRefresh} onChange={(e) => changeAutoRefresh(e.target.checked)} />
            {active ? t("resourceMonitor.autoRefreshOn") : t("resourceMonitor.autoRefreshPaused")}
          </label>
          <button type="button" className="button" onClick={() => setTick((n) => n + 1)}>
            <Icon name="refresh" />
            {t("resourceMonitor.refreshNow")}
          </button>
          {snapshot && (
            <span className="muted mono rm-updated">
              {t("resourceMonitor.updatedAt", {
                time: new Date(snapshot.captured_at_ms).toLocaleTimeString(i18n.resolvedLanguage),
              })}
            </span>
          )}
        </div>

        {failure !== null && <FailureNotice failure={failure} />}
        {notice && (
          <p className="rm-notice" role="status">
            {notice.already_exited
              ? t("resourceMonitor.alreadyExitedNotice", { pid: notice.pid })
              : t("resourceMonitor.terminatedNotice", { pid: notice.pid, signal: notice.signal_sent })}
          </p>
        )}
        {terminateTarget && (
          <ConfirmTerminate
            key={terminateTarget.process.pid}
            target={terminateTarget}
            onCancel={() => setTerminateTarget(null)}
            onTerminated={(result) => {
              setTerminateTarget(null);
              setNotice(result);
              setTick((n) => n + 1);
            }}
          />
        )}

        {snapshot && (
          <>
            {noMatch && <p className="muted">{t("resourceMonitor.noFilterMatch")}</p>}
            <section className="rm-section">
              <h3>{t("resourceMonitor.sessionsSection", { count: visibleSessions.length })}</h3>
              {sessions.length === 0 ? (
                <p className="muted">{t("resourceMonitor.emptySessions")}</p>
              ) : (
                <ul className="rm-groups">
                  {visibleSessions.map(({ group, matchedPids }) => (
                    <GroupRow
                      key={group.key}
                      group={group}
                      matchedPids={matchedPids}
                      open={isOpen(group.key, matchedPids)}
                      onToggle={() => toggle(group.key)}
                      onTerminate={setTerminateTarget}
                      tags={
                        <>
                          <span className="tag">{group.data.workspace_name}</span>
                          <span className="tag mono">{group.data.driver_id}</span>
                          {group.data.in_process_harness && (
                            <span className="tag accent">
                              {t("resourceMonitor.inProcessBadge", { daemon: daemonLabel })}
                            </span>
                          )}
                          <span className="tone-badge" data-tone={group.data.status}>
                            {t(`sessionStatus.${group.data.status}`)}
                          </span>
                        </>
                      }
                      hint={
                        group.data.in_process_harness && (
                          <p className="rm-hint muted">
                            {t("resourceMonitor.inProcessHint", { daemon: daemonLabel, pid: snapshot.daemon.pid })}
                          </p>
                        )
                      }
                    />
                  ))}
                </ul>
              )}
            </section>
            <section className="rm-section">
              <h3>{t("resourceMonitor.ptysSection", { count: visiblePtys.length })}</h3>
              {ptys.length === 0 ? (
                <p className="muted">{t("resourceMonitor.emptyPtys")}</p>
              ) : (
                <ul className="rm-groups">
                  {visiblePtys.map(({ group, matchedPids }) => (
                    <GroupRow
                      key={group.key}
                      group={group}
                      matchedPids={matchedPids}
                      open={isOpen(group.key, matchedPids)}
                      onToggle={() => toggle(group.key)}
                      onTerminate={setTerminateTarget}
                      tags={
                        <>
                          <span className="tag mono">{group.data.pty_id}</span>
                          <span className="tag">{group.data.workspace_name}</span>
                          <span className="tone-badge" data-tone={group.data.alive ? "running" : "stopped"}>
                            {t(group.data.alive ? "resourceMonitor.ptyAlive" : "resourceMonitor.ptyExited")}
                          </span>
                        </>
                      }
                    />
                  ))}
                </ul>
              )}
            </section>
          </>
        )}
      </div>
    </Modal>
  );
}
