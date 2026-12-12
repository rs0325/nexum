import type {
  ImportCandidateSummary,
  ImportPreviewResult,
  ImportSourceKind,
  SessionSummary,
} from "@nexum/rpc-types";
import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { useAction } from "../components/useAction";
import { useCore, useCoreState } from "../core-store";
import { formatBytes, useLatestRequest } from "../panels/remoteShared";
import { FailureNotice, Modal, Section } from "./RemotePwaShared";

const SOURCES: ImportSourceKind[] = ["codex", "gemini_cli", "opencode", "claude_code", "t3_code"];

function candidateKey(c: { source_kind: ImportSourceKind; source_path: string }): string {
  return `${c.source_kind}:${c.source_path}`;
}

function NativeResumeBadge({ available, driverId }: { available: boolean; driverId?: string }) {
  const { t } = useTranslation();
  return (
    <span className="tag" data-native-resume={available}>
      {available ? t("sessionImport.nativeResume", { driver: driverId ?? "" }) : t("sessionImport.forkOnly")}
    </span>
  );
}

function Preview({ preview }: { preview: ImportPreviewResult }) {
  const { t } = useTranslation();
  const messages = [...preview.first_messages, ...preview.last_messages];
  return (
    <div className="rpwa-preview" aria-label={t("sessionImport.previewTitle")}>
      <p>
        <strong>{preview.title}</strong>{" "}
        <NativeResumeBadge available={preview.native_resume_available} driverId={preview.native_resume_driver_id} />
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

/** 取り込んだ（または既存の）セッションの会話を、任意の別ドライバーへ引き継ぐ新規セッションとして開始する。 */
function ForkSession({
  initialSessionId,
  onForked,
}: {
  initialSessionId: string | null;
  onForked: (session: SessionSummary) => void;
}) {
  const { t } = useTranslation();
  const { store } = useCore();
  const sessionMap = useCoreState((s) => s.sessions);
  const drivers = useCoreState((s) => s.drivers);
  const sessions = useMemo(() => Object.values(sessionMap).sort((a, b) => b.updated_at_ms - a.updated_at_ms), [sessionMap]);
  const available = drivers.filter((d) => d.availability.available);
  const [sourceId, setSourceId] = useState(initialSessionId ?? "");
  const [driverId, setDriverId] = useState("");
  const action = useAction();
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  useEffect(() => {
    if (initialSessionId) setSourceId(initialSessionId);
  }, [initialSessionId]);
  const source = sourceId || sessions[0]?.session_id || "";
  const target = driverId || available[0]?.driver_id || "";

  const submit = (event: FormEvent) => {
    event.preventDefault();
    void action.run(async () => {
      const session = await store.forkSession({ source_session_id: source, target_driver_id: target });
      // モーダルを閉じた後に応答が届いても画面遷移させない。
      if (mounted.current) onForked(session);
    });
  };

  return (
    <Section title={t("sessionImport.forkTitle")}>
      <form className="rpwa-form" onSubmit={submit}>
        <label>
          <span>{t("sessionImport.forkSource")}</span>
          <select value={source} onChange={(e) => setSourceId(e.target.value)}>
            {sessions.map((s) => (
              <option key={s.session_id} value={s.session_id}>
                {s.title}
              </option>
            ))}
          </select>
        </label>
        <label>
          <span>{t("sessionImport.forkDriver")}</span>
          <select value={target} onChange={(e) => setDriverId(e.target.value)}>
            {available.map((d) => (
              <option key={d.driver_id} value={d.driver_id}>
                {d.display_name}
              </option>
            ))}
          </select>
        </label>
        <button type="submit" className="button primary" disabled={action.pending || !source || !target}>
          {t("sessionImport.fork")}
        </button>
      </form>
      {action.failure !== null && <FailureNotice failure={action.failure} />}
    </Section>
  );
}

/** 他エージェントのローカル会話ログを検出・プレビューして取り込み、別ドライバーへのフォークを開始するウィザード。 */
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
  const activeWorkspaceId = useCoreState((s) => s.activeWorkspaceId);
  const [kinds, setKinds] = useState<ImportSourceKind[]>(SOURCES);
  const [customPath, setCustomPath] = useState("");
  const [candidates, setCandidates] = useState<ImportCandidateSummary[] | null>(null);
  const [selected, setSelected] = useState<ImportCandidateSummary | null>(null);
  const [preview, setPreview] = useState<ImportPreviewResult | null>(null);
  const [workspaceId, setWorkspaceId] = useState("");
  const [bindNative, setBindNative] = useState(true);
  const [imported, setImported] = useState<SessionSummary | null>(null);
  const discover = useAction();
  const previewReq = useLatestRequest();
  const executeAction = useAction();

  const runDiscover = () =>
    discover.run(async () => {
      const result = await store.discoverImports({
        source_kinds: kinds,
        ...(customPath.trim() ? { custom_path: customPath.trim() } : {}),
      });
      setCandidates(result.candidates);
    });

  useEffect(() => {
    void runDiscover();
    // 初回表示時に既定の探索先を走査する。
  }, []);

  // 再検出で選択中の候補が消えたら選択とプレビューを破棄する。
  useEffect(() => {
    if (!selected || candidates?.some((c) => candidateKey(c) === candidateKey(selected))) return;
    setSelected(null);
    setPreview(null);
    setImported(null);
    previewReq.reset();
  }, [candidates]);

  const select = (candidate: ImportCandidateSummary) => {
    setSelected(candidate);
    setPreview(null);
    setImported(null);
    executeAction.clearError();
    setWorkspaceId(candidate.matched_workspace_id ?? "");
    void previewReq.run(
      () => store.previewImport({ source_kind: candidate.source_kind, source_path: candidate.source_path }),
      setPreview,
    );
  };

  const targetWorkspace = workspaces[workspaceId] ? workspaceId : (activeWorkspaceId ?? "");

  const execute = () => {
    if (!selected) return;
    const candidate = selected;
    const key = candidateKey(candidate);
    const request = {
      workspace_id: targetWorkspace,
      source_kind: candidate.source_kind,
      source_path: candidate.source_path,
      bind_native_resume: bindNative && candidate.native_resume_available,
    };
    return executeAction.run(async () => {
      const session = await store.importSession(request);
      setImported(session);
      setCandidates((list) => list?.map((c) => (candidateKey(c) === key ? { ...c, already_imported: true } : c)) ?? null);
    });
  };

  const toggleKind = (kind: ImportSourceKind) =>
    setKinds((list) => (list.includes(kind) ? list.filter((k) => k !== kind) : [...list, kind]));

  return (
    <Modal title={t("sessionImport.title")} onClose={onClose}>
      <div data-session-import-root="">
        <Section title={t("sessionImport.discoverTitle")}>
          <form
            className="rpwa-form"
            onSubmit={(event) => {
              event.preventDefault();
              void runDiscover();
            }}
          >
            <fieldset className="rpwa-sources">
              <legend>{t("sessionImport.sourcesLabel")}</legend>
              {SOURCES.map((kind) => (
                <label key={kind} className="rpwa-check">
                  <input type="checkbox" checked={kinds.includes(kind)} onChange={() => toggleKind(kind)} />
                  {t(`sessionImport.sources.${kind}`)}
                </label>
              ))}
            </fieldset>
            <label>
              <span>
                {t("sessionImport.customPath")} <span className="muted">({t("common.optional")})</span>
              </span>
              <input className="mono" value={customPath} onChange={(e) => setCustomPath(e.target.value)} />
            </label>
            <button type="submit" className="button" disabled={discover.pending || executeAction.pending || kinds.length === 0}>
              {t("sessionImport.discover")}
            </button>
          </form>
          {discover.failure !== null && <FailureNotice failure={discover.failure} />}
          {candidates?.length === 0 && <p className="muted">{t("sessionImport.noCandidates")}</p>}
          {candidates && candidates.length > 0 && (
            <ul className="rpwa-list" aria-label={t("sessionImport.candidates")}>
              {candidates.map((c) => (
                <li key={candidateKey(c)} aria-current={selected !== null && candidateKey(selected) === candidateKey(c)}>
                  <button
                    type="button"
                    className="rpwa-candidate"
                    disabled={executeAction.pending}
                    onClick={() => select(c)}
                  >
                    <span className="tag">{t(`sessionImport.sources.${c.source_kind}`)}</span>
                    <strong>{c.title ?? c.source_display_hint}</strong>
                    <span className="muted mono">{formatBytes(c.file_size_bytes)}</span>
                  </button>
                  {c.already_imported && <span className="tag">{t("sessionImport.alreadyImported")}</span>}
                </li>
              ))}
            </ul>
          )}
        </Section>
        {selected && (
          <Section title={t("sessionImport.previewTitle")}>
            {preview && <Preview preview={preview} />}
            <div className="rpwa-form">
              <label>
                <span>{t("sessionImport.workspace")}</span>
                <select value={targetWorkspace} onChange={(e) => setWorkspaceId(e.target.value)}>
                  {workspaceOrder.map((id) => (
                    <option key={id} value={id}>
                      {workspaces[id].name}
                    </option>
                  ))}
                </select>
              </label>
              {selected.native_resume_available && (
                <label className="rpwa-check">
                  <input type="checkbox" checked={bindNative} onChange={(e) => setBindNative(e.target.checked)} />
                  {t("sessionImport.bindNative")}
                </label>
              )}
              <button
                type="button"
                className="button primary"
                disabled={executeAction.pending || !preview || !targetWorkspace}
                onClick={() => void execute()}
              >
                {t("sessionImport.execute")}
              </button>
            </div>
            {imported && (
              <p role="status">
                {t("sessionImport.imported", { title: imported.title })}{" "}
                <button
                  type="button"
                  className="button"
                  onClick={() => onOpenSession(imported.workspace_id, imported.session_id)}
                >
                  {t("sessionImport.openSession")}
                </button>
              </p>
            )}
            {previewReq.failure !== null && <FailureNotice failure={previewReq.failure} />}
            {executeAction.failure !== null && <FailureNotice failure={executeAction.failure} />}
          </Section>
        )}
        <ForkSession
          initialSessionId={imported?.session_id ?? null}
          onForked={(session) => onOpenSession(session.workspace_id, session.session_id)}
        />
      </div>
    </Modal>
  );
}
