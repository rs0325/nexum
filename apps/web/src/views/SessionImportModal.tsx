import type {
  ImportCandidateSummary,
  ImportExecuteParams,
  ImportExecuteResult,
  ImportPreviewResult,
  ImportSourceKind,
} from "@nexum/rpc-types";
import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { PathPickerInput } from "../components/PathPickerInput";
import { useAction } from "../components/useAction";
import { useCore, useCoreState } from "../core-store";
import { formatBytes, formatTime, rpcErrorCode, useLatestRequest } from "../panels/remoteShared";
import { FailureNotice, Modal, Section } from "./RemotePwaShared";

const SOURCES: ImportSourceKind[] = [
  "t3_code",
  "antigravity",
  "claude_code",
  "codex",
  "gemini_cli",
  "opencode",
  "cursor",
  "github_copilot",
  "cline",
  "roo_code",
  "continue_dev",
  "aider",
];

const SESSION_FILE_EXTENSIONS = ["sqlite", "sqlite3", "db", "vscdb", "jsonl", "json", "md"];

type Filter = ImportSourceKind | "all";

/** `cwd_hint` から割当先を決められない候補の救済指定。`workspaceId` が空なら `root` を使う。 */
interface Fallback {
  workspaceId: string;
  root: string;
}

interface BatchFailure {
  title: string;
  failure: unknown;
}

function candidateKey(c: ImportCandidateSummary): string {
  return `${c.source_kind}:${c.source_path}::${c.source_session_key}`;
}

/** 候補を `candidateKey` で重複排除して最新情報へ更新し、更新日時の降順に並べる。ローカルで引き継ぎ済みにした状態は保持する。 */
function mergeCandidates(
  list: ImportCandidateSummary[] | null,
  incoming: ImportCandidateSummary[],
): ImportCandidateSummary[] {
  const byKey = new Map((list ?? []).map((c) => [candidateKey(c), c]));
  for (const c of incoming) {
    const prev = byKey.get(candidateKey(c));
    byKey.set(
      candidateKey(c),
      prev?.already_imported
        ? {
            ...c,
            already_imported: true,
            existing_session_id: c.existing_session_id ?? prev.existing_session_id,
            matched_workspace_id: c.matched_workspace_id ?? prev.matched_workspace_id,
            matched_workspace_name: c.matched_workspace_name ?? prev.matched_workspace_name,
            workspace_will_be_created: false,
          }
        : c,
    );
  }
  return [...byKey.values()].sort((a, b) => (b.modified_at_ms ?? 0) - (a.modified_at_ms ?? 0));
}

function baseName(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

function candidateTitle(c: ImportCandidateSummary): string {
  return c.title ?? c.source_display_hint;
}

function WorkspaceBadge({ candidate, needsFolder }: { candidate: ImportCandidateSummary; needsFolder: boolean }) {
  const { t } = useTranslation();
  const root = candidate.resolved_workspace_root ?? candidate.cwd_hint;
  if (needsFolder) {
    return (
      <span className="rpwa-ws-badge" data-kind="needs-folder">
        {t("sessionImport.wsNeedsFolder")}
      </span>
    );
  }
  if (candidate.matched_workspace_name) {
    return (
      <span className="rpwa-ws-badge" data-kind="matched">
        {t("sessionImport.wsMatched", { name: candidate.matched_workspace_name })}
      </span>
    );
  }
  if (!root) {
    return (
      <span className="rpwa-ws-badge" data-kind="needs-folder">
        {t("sessionImport.wsNeedsFolder")}
      </span>
    );
  }
  return (
    <span className="rpwa-ws-badge" data-kind="created">
      {t("sessionImport.wsCreated", { name: baseName(root) })}
    </span>
  );
}

function Preview({ preview }: { preview: ImportPreviewResult }) {
  const { t } = useTranslation();
  const messages = [...preview.first_messages, ...preview.last_messages];
  return (
    <div className="rpwa-preview">
      <p>
        <strong>{preview.title}</strong>
      </p>
      <p className="muted">
        {t("sessionImport.counts", { turns: preview.turn_count, messages: preview.message_count })}
        {preview.skipped_lines > 0 && ` · ${t("sessionImport.skipped", { count: preview.skipped_lines })}`}
      </p>
      <ul className="rpwa-messages">
        {messages.map((m, i) => (
          <li key={i}>
            <span className="tag">{m.role}</span> {m.excerpt}
          </li>
        ))}
      </ul>
    </div>
  );
}

/**
 * 他ツールのローカル会話を自動検出し、割当先ワークスペースを自動解決したまま 1 クリック（または一括）で引き継ぐモーダル。
 * 割当先を決められない候補だけ、既存ワークスペースかプロジェクトフォルダの指定を求める。
 */
export default function SessionImportModal({
  onClose,
  onOpenSession,
}: {
  onClose: () => void;
  onOpenSession: (workspaceId: string, sessionId: string) => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const workspaces = useCoreState((s) => s.workspaces);
  const workspaceOrder = useCoreState((s) => s.workspaceOrder);
  const sessions = useCoreState((s) => s.sessions);
  const activeWorkspaceId = useCoreState((s) => s.activeWorkspaceId);
  const [customPath, setCustomPath] = useState("");
  const [candidates, setCandidates] = useState<ImportCandidateSummary[] | null>(null);
  const [filter, setFilter] = useState<Filter>("all");
  const [query, setQuery] = useState("");
  const [checked, setChecked] = useState<string[]>([]);
  const [selected, setSelected] = useState<ImportCandidateSummary | null>(null);
  const [preview, setPreview] = useState<ImportPreviewResult | null>(null);
  const [fallbacks, setFallbacks] = useState<Record<string, Fallback>>({});
  const [folderRequired, setFolderRequired] = useState<string[]>([]);
  const [progress, setProgress] = useState<{ done: number; total: number } | null>(null);
  const [batchFailures, setBatchFailures] = useState<BatchFailure[]>([]);
  const [lastImported, setLastImported] = useState<ImportExecuteResult | null>(null);
  const discover = useAction();
  const previewReq = useLatestRequest();
  const sourceDiscoverReq = useLatestRequest();
  /** 表示中の候補を得た探索スコープと、そのスコープで個別探索の結果を反映済みのツール。 */
  const scopePath = useRef("");
  const loadedSourcesRef = useRef(new Set<ImportSourceKind>());
  /** 最新の個別探索。古い要求の完了で新しい要求の記録を消さないよう、要求ごとの識別に同一性を使う。 */
  const inFlightKindRef = useRef<{ kind: ImportSourceKind } | null>(null);
  const executeAction = useAction();
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const activeRoot = activeWorkspaceId ? workspaces[activeWorkspaceId]?.root_path : undefined;
  const busy = executeAction.pending;

  const cancelSourceDiscover = () => {
    inFlightKindRef.current = null;
    sourceDiscoverReq.reset();
  };

  const runDiscover = () => {
    cancelSourceDiscover();
    return discover.run(async () => {
      const path = customPath.trim();
      const result = await store.discoverImports(path ? { custom_path: path } : {});
      if (!mounted.current) return;
      scopePath.current = path;
      loadedSourcesRef.current.clear();
      setCandidates(result.candidates);
    });
  };

  /**
   * 全体探索の上限で漏れた候補を拾うため、結果を未反映のツールを選んだときだけそのツールを再探索してマージする。
   * 全体探索中は旧スコープで探索せず、完了後の選択で再探索する。
   */
  const selectFilter = (kind: Filter) => {
    setFilter(kind);
    if (kind === "all" || loadedSourcesRef.current.has(kind)) {
      cancelSourceDiscover();
      return;
    }
    if (discover.pending || inFlightKindRef.current?.kind === kind) return;
    const request = { kind };
    inFlightKindRef.current = request;
    const path = scopePath.current;
    void sourceDiscoverReq
      .run(
        () => store.discoverImports({ source_kinds: [kind], ...(path ? { custom_path: path } : {}) }),
        (result) => {
          loadedSourcesRef.current.add(kind);
          setCandidates((list) => mergeCandidates(list, result.candidates));
        },
      )
      .then(() => {
        if (inFlightKindRef.current === request) inFlightKindRef.current = null;
      });
  };

  useEffect(() => {
    void runDiscover();
    // 初回表示時に 12 ツールの既定探索先を走査する。
  }, []);

  // 再検出で消えた候補の選択とプレビューを破棄する。
  useEffect(() => {
    const keys = new Set(candidates?.map(candidateKey));
    setChecked((list) => list.filter((key) => keys.has(key)));
    if (!selected || keys.has(candidateKey(selected))) return;
    setSelected(null);
    setPreview(null);
    previewReq.reset();
  }, [candidates]);

  const counts = useMemo(() => {
    const map = new Map<ImportSourceKind, number>();
    for (const c of candidates ?? []) map.set(c.source_kind, (map.get(c.source_kind) ?? 0) + 1);
    return map;
  }, [candidates]);

  const visible = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return (candidates ?? []).filter((c) => {
      if (filter !== "all" && c.source_kind !== filter) return false;
      if (!needle) return true;
      return [c.title, c.source_display_hint, c.cwd_hint, c.resolved_workspace_root, c.matched_workspace_name].some((v) =>
        v?.toLowerCase().includes(needle),
      );
    });
  }, [candidates, filter, query]);

  const needsFolder = (c: ImportCandidateSummary) =>
    folderRequired.includes(candidateKey(c)) || (!c.matched_workspace_id && !c.resolved_workspace_root && !c.cwd_hint);

  const fallbackReady = (c: ImportCandidateSummary) => {
    const fallback = fallbacks[candidateKey(c)];
    return !needsFolder(c) || Boolean(fallback && (workspaces[fallback.workspaceId] || fallback.root.trim()));
  };

  const executeParams = (c: ImportCandidateSummary): ImportExecuteParams => {
    const fallback = needsFolder(c) ? fallbacks[candidateKey(c)] : undefined;
    return {
      source_kind: c.source_kind,
      source_path: c.source_path,
      source_session_key: c.source_session_key,
      ...(fallback && workspaces[fallback.workspaceId]
        ? { workspace_id: fallback.workspaceId }
        : fallback?.root.trim()
          ? { workspace_root_override: fallback.root.trim() }
          : {}),
    };
  };

  const markImported = (c: ImportCandidateSummary, result: ImportExecuteResult) => {
    const key = candidateKey(c);
    setCandidates(
      (list) =>
        list?.map((item) =>
          candidateKey(item) === key
            ? {
                ...item,
                already_imported: true,
                existing_session_id: result.session.session_id,
                matched_workspace_id: result.workspace.workspace_id,
                matched_workspace_name: result.workspace.name,
                workspace_will_be_created: false,
              }
            : item,
        ) ?? null,
    );
    setChecked((list) => list.filter((k) => k !== key));
    setFolderRequired((list) => list.filter((k) => k !== key));
  };

  /** 割当先を決められなかった候補は救済指定を求める状態へ切り替え、プレビューを開く。 */
  const requireFolder = (c: ImportCandidateSummary) => {
    setFolderRequired((list) => (list.includes(candidateKey(c)) ? list : [...list, candidateKey(c)]));
    if (!selected || candidateKey(selected) !== candidateKey(c)) select(c);
  };

  const importOne = (c: ImportCandidateSummary) => {
    if (!fallbackReady(c)) {
      requireFolder(c);
      return;
    }
    setBatchFailures([]);
    void executeAction.run(async () => {
      try {
        const result = await store.importSession(executeParams(c));
        if (!mounted.current) return;
        markImported(c, result);
        onOpenSession(result.workspace.workspace_id, result.session.session_id);
      } catch (err) {
        if (mounted.current && rpcErrorCode(err) === "invalid_params") requireFolder(c);
        throw err;
      }
    });
  };

  const importChecked = () => {
    const targets = (candidates ?? [])
      .filter((c) => checked.includes(candidateKey(c)))
      .sort((a, b) => (b.modified_at_ms ?? 0) - (a.modified_at_ms ?? 0));
    if (targets.length === 0) return;
    setBatchFailures([]);
    setLastImported(null);
    void executeAction.run(async () => {
      const failures: BatchFailure[] = [];
      let first: ImportExecuteResult | null = null;
      for (const [index, c] of targets.entries()) {
        if (!mounted.current) return;
        setProgress({ done: index + 1, total: targets.length });
        try {
          const result = await store.importSession(executeParams(c));
          first ??= result;
          if (mounted.current) markImported(c, result);
        } catch (err) {
          failures.push({ title: candidateTitle(c), failure: err });
          if (mounted.current && rpcErrorCode(err) === "invalid_params") {
            setFolderRequired((list) => (list.includes(candidateKey(c)) ? list : [...list, candidateKey(c)]));
          }
        }
      }
      if (!mounted.current) return;
      setProgress(null);
      if (first && failures.length === 0) {
        onOpenSession(first.workspace.workspace_id, first.session.session_id);
        return;
      }
      setBatchFailures(failures);
      setLastImported(first);
    });
  };

  const openExisting = (c: ImportCandidateSummary) => {
    const sessionId = c.existing_session_id;
    const workspaceId = (sessionId && sessions[sessionId]?.workspace_id) ?? c.matched_workspace_id;
    if (sessionId && workspaceId) onOpenSession(workspaceId, sessionId);
  };

  const select = (c: ImportCandidateSummary) => {
    setSelected(c);
    setPreview(null);
    executeAction.clearError();
    void previewReq.run(
      () =>
        store.previewImport({
          source_kind: c.source_kind,
          source_path: c.source_path,
          source_session_key: c.source_session_key,
        }),
      setPreview,
    );
  };

  const toggleChecked = (key: string) =>
    setChecked((list) => (list.includes(key) ? list.filter((k) => k !== key) : [...list, key]));

  const setFallback = (key: string, patch: Partial<Fallback>) =>
    setFallbacks((map) => ({ ...map, [key]: { ...(map[key] ?? { workspaceId: "", root: "" }), ...patch } }));

  const selectedKey = selected ? candidateKey(selected) : null;
  const current = selectedKey ? (candidates?.find((c) => candidateKey(c) === selectedKey) ?? selected) : null;
  const currentFallback = selectedKey ? fallbacks[selectedKey] : undefined;

  return (
    <Modal title={t("sessionImport.title")} onClose={onClose}>
      <div data-session-import-root="">
        <Section title={t("sessionImport.discoverTitle")}>
          <div className="rpwa-chips" role="group" aria-label={t("sessionImport.sourcesLabel")}>
            {(["all", ...SOURCES] as Filter[]).map((kind) => {
              const count = kind === "all" ? (candidates?.length ?? 0) : (counts.get(kind) ?? 0);
              return (
                <button
                  key={kind}
                  type="button"
                  className="rpwa-chip"
                  aria-pressed={filter === kind}
                  data-empty={count === 0 || undefined}
                  onClick={() => selectFilter(kind)}
                >
                  {kind === "all" ? t("sessionImport.filterAll") : t(`sessionImport.sources.${kind}`)}
                  <span className="rpwa-chip-count">{count}</span>
                </button>
              );
            })}
          </div>
          <input
            type="search"
            className="rpwa-search"
            value={query}
            aria-label={t("sessionImport.search")}
            placeholder={t("sessionImport.searchPlaceholder")}
            onChange={(e) => setQuery(e.target.value)}
          />
          <details className="rpwa-advanced">
            <summary>{t("sessionImport.advanced")}</summary>
            <form
              className="rpwa-form"
              onSubmit={(event) => {
                event.preventDefault();
                void runDiscover();
              }}
            >
              <PathPickerInput
                label={t("sessionImport.customPath")}
                mode="directory"
                value={customPath}
                defaultPath={activeRoot}
                placeholder={t("sessionImport.customPathPlaceholder")}
                onChange={setCustomPath}
                browseLabel={t("sessionImport.browseFolder")}
                secondaryAction={{
                  mode: "file",
                  label: t("sessionImport.browseFile"),
                  filters: [{ name: t("sessionImport.sessionFiles"), extensions: SESSION_FILE_EXTENSIONS }],
                }}
              />
              <button type="submit" className="button" disabled={discover.pending || busy}>
                {t("sessionImport.discover")}
              </button>
            </form>
          </details>
          {discover.failure !== null && <FailureNotice failure={discover.failure} />}
          {sourceDiscoverReq.failure !== null && <FailureNotice failure={sourceDiscoverReq.failure} />}
          {(discover.pending && candidates === null) || (sourceDiscoverReq.pending && visible.length === 0) ? (
            <p className="muted">{t("sessionImport.discovering")}</p>
          ) : candidates?.length === 0 ? (
            <p className="muted">{t("sessionImport.noCandidates")}</p>
          ) : (
            candidates &&
            visible.length === 0 && <p className="muted">{t("sessionImport.noMatches")}</p>
          )}
          {visible.length > 0 && (
            <ul className="rpwa-list" aria-label={t("sessionImport.candidates")}>
              {visible.map((c) => {
                const key = candidateKey(c);
                const title = candidateTitle(c);
                return (
                  <li key={key} aria-current={selectedKey === key}>
                    {!c.already_imported && (
                      <input
                        type="checkbox"
                        aria-label={t("sessionImport.selectCandidate", { title })}
                        checked={checked.includes(key)}
                        disabled={busy || !fallbackReady(c)}
                        onChange={() => toggleChecked(key)}
                      />
                    )}
                    <button type="button" className="rpwa-candidate" disabled={busy} onClick={() => select(c)}>
                      <span className="tag">{t(`sessionImport.sources.${c.source_kind}`)}</span>
                      <strong>{title}</strong>
                      <WorkspaceBadge candidate={c} needsFolder={needsFolder(c)} />
                      {c.worktree_path_hint && (
                        <span className="tag mono">{t("sessionImport.worktree", { name: baseName(c.worktree_path_hint) })}</span>
                      )}
                      <span className="muted mono">
                        {formatBytes(c.file_size_bytes)}
                        {c.modified_at_ms !== undefined && ` · ${formatTime(c.modified_at_ms)}`}
                      </span>
                    </button>
                    {c.already_imported ? (
                      <span className="rpwa-row">
                        <span className="tag">{t("sessionImport.alreadyImported")}</span>
                        {c.existing_session_id && (
                          <button
                            type="button"
                            className="button"
                            aria-label={t("sessionImport.openExisting", { title })}
                            disabled={busy}
                            onClick={() => openExisting(c)}
                          >
                            {t("sessionImport.openSession")}
                          </button>
                        )}
                      </span>
                    ) : (
                      <button
                        type="button"
                        className="button primary"
                        aria-label={t("sessionImport.continueThis", { title })}
                        disabled={busy}
                        onClick={() => importOne(c)}
                      >
                        {t("sessionImport.continue")}
                      </button>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </Section>
        {current && (
          <Section title={t("sessionImport.previewTitle")}>
            {preview && <Preview preview={preview} />}
            <p>
              <WorkspaceBadge candidate={current} needsFolder={needsFolder(current)} />
            </p>
            {needsFolder(current) && !current.already_imported && (
              <div className="rpwa-form">
                <p className="muted">{t("sessionImport.fallbackHint")}</p>
                {workspaceOrder.length > 0 && (
                  <label>
                    <span>{t("sessionImport.fallbackWorkspace")}</span>
                    <select
                      value={currentFallback?.workspaceId ?? ""}
                      onChange={(e) => setFallback(candidateKey(current), { workspaceId: e.target.value })}
                    >
                      <option value="">{t("sessionImport.fallbackUseFolder")}</option>
                      {workspaceOrder.map((id) => (
                        <option key={id} value={id}>
                          {workspaces[id].name}
                        </option>
                      ))}
                    </select>
                  </label>
                )}
                {!workspaces[currentFallback?.workspaceId ?? ""] && (
                  <PathPickerInput
                    label={t("sessionImport.fallbackFolder")}
                    mode="directory"
                    value={currentFallback?.root ?? ""}
                    defaultPath={current.cwd_hint ?? activeRoot}
                    onChange={(root) => setFallback(candidateKey(current), { root })}
                  />
                )}
              </div>
            )}
            {current.already_imported ? (
              current.existing_session_id && (
                <button type="button" className="button" disabled={busy} onClick={() => openExisting(current)}>
                  {t("sessionImport.openSession")}
                </button>
              )
            ) : (
              <button
                type="button"
                className="button primary"
                disabled={busy || !fallbackReady(current)}
                onClick={() => importOne(current)}
              >
                {t("sessionImport.continue")}
              </button>
            )}
            {previewReq.failure !== null && <FailureNotice failure={previewReq.failure} />}
          </Section>
        )}
        {progress === null && executeAction.failure !== null && <FailureNotice failure={executeAction.failure} />}
        {batchFailures.length > 0 && (
          <div className="rpwa-batch-summary" role="status">
            <p>
              {t(lastImported ? "sessionImport.batchSummary" : "sessionImport.batchAllFailed", {
                failed: batchFailures.length,
              })}
            </p>
            <ul>
              {batchFailures.map((f, i) => (
                <li key={i}>
                  <strong>{f.title}</strong>
                  <FailureNotice failure={f.failure} />
                </li>
              ))}
            </ul>
            {lastImported && (
              <button
                type="button"
                className="button"
                onClick={() => onOpenSession(lastImported.workspace.workspace_id, lastImported.session.session_id)}
              >
                {t("sessionImport.openFirst", { title: lastImported.session.title })}
              </button>
            )}
          </div>
        )}
        {(checked.length > 0 || progress !== null) && (
          <div className="rpwa-batchbar">
            {progress !== null && (
              <span role="status">{t("sessionImport.progress", { done: progress.done, total: progress.total })}</span>
            )}
            <button type="button" className="button primary" disabled={busy} onClick={importChecked}>
              {t("sessionImport.continueSelected", { count: checked.length })}
            </button>
          </div>
        )}
      </div>
    </Modal>
  );
}
