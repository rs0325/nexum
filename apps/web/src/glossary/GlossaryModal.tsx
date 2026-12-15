import "./glossary.css";
import type {
  AuthLayer,
  DriverDescriptor,
  GlossaryCategoryKind,
  GlossaryConflictPolicy,
  GlossaryEntryRecord,
  GlossaryEntrySource,
  GlossaryExtraSense,
  GlossaryScope,
  GlossaryScopeTarget,
  GlossarySettings,
  GlossarySettingsUpdateParams,
  ProjectRecord,
  SessionSummary,
  WorkspaceRecord,
} from "@nexum/rpc-types";
import { useEffect, useMemo, useRef, useState, type ChangeEvent } from "react";
import { useTranslation } from "react-i18next";
import { useAction } from "../components/useAction";
import { useCore, useCoreState } from "../core-store";
import { RpcErrorNotice } from "../panels/remoteShared";
import { Modal } from "../views/RemotePwaShared";
import {
  glossaryLanguage,
  useGlossaryState,
  useGlossaryStore,
  type GlossaryModalRequest,
  type GlossaryModalTab,
} from "./glossaryStore";
import {
  draftFromEntry,
  emptyDraft,
  GLOSSARY_CATEGORIES,
  glossaryCategoryLabel,
  GlossaryEntryForm,
  glossaryScopeLabel,
  upsertParams,
  type GlossaryEntryDraft,
} from "./GlossaryPopover";
import { localizeBuiltinSense, searchBuiltinGlossary } from "./resolver";

const TABS: readonly GlossaryModalTab[] = ["settings", "custom", "builtin"];
/** `harness_name` を受け付ける内蔵ハーネスのドライバー ID。 */
const HARNESS_DRIVER_ID = "nexum-harness";
export const IMPORT_MAX_BYTES = 1024 * 1024;
export const IMPORT_MAX_ENTRIES = 2000;

const AUTH_LAYER_KEYS: Record<AuthLayer, string> = {
  plan_cli: "glossary.settings.authLayerPlanCli",
  api_key_or_iam: "glossary.settings.authLayerApiKey",
  mock: "glossary.settings.authLayerMock",
};

const clamp = (value: number, min: number, max: number) =>
  Math.min(max, Math.max(min, Number.isFinite(value) ? Math.round(value) : min));

function settingsDraft({ updated_at_ms: _, ...params }: GlossarySettings): GlossarySettingsUpdateParams {
  return params;
}

function SettingsForm({ settings, drivers }: { settings: GlossarySettings; drivers: DriverDescriptor[] }) {
  const { t } = useTranslation();
  const store = useGlossaryStore();
  const [draft, setDraft] = useState(() => settingsDraft(settings));
  const [saved, setSaved] = useState(false);
  const action = useAction();
  const set = <K extends keyof GlossarySettingsUpdateParams>(key: K, value: GlossarySettingsUpdateParams[K]) => {
    setSaved(false);
    setDraft((prev) => ({ ...prev, [key]: value }));
  };
  const isHarness = draft.driver_id === HARNESS_DRIVER_ID;
  const selected = drivers.find((driver) => driver.driver_id === draft.driver_id);
  const save = () =>
    void action.run(async () => {
      const next = await store.updateSettings({
        ...draft,
        driver_id: draft.driver_id || undefined,
        model_override: draft.model_override?.trim() || undefined,
        harness_name: isHarness ? draft.harness_name?.trim() || undefined : undefined,
        max_context_chars: clamp(draft.max_context_chars, 80, 400),
        timeout_secs: clamp(draft.timeout_secs, 5, 60),
      });
      setDraft(settingsDraft(next));
      setSaved(true);
    });
  const check = (key: "annotations_enabled" | "auto_extract_conversation" | "highlight_unknown_acronyms" | "agent_enabled" | "auto_cache", label: string) => (
    <label className="rpwa-check">
      <input type="checkbox" checked={draft[key]} onChange={(e) => set(key, e.target.checked)} />
      {label}
    </label>
  );
  return (
    <form
      className="rpwa-form"
      onSubmit={(event) => {
        event.preventDefault();
        save();
      }}
    >
      <h3 className="nx-glossary-heading">{t("glossary.settings.displaySection")}</h3>
      {check("annotations_enabled", t("glossary.settings.annotationsEnabled"))}
      {check("auto_extract_conversation", t("glossary.settings.autoExtractConversation"))}
      {check("highlight_unknown_acronyms", t("glossary.settings.highlightUnknownAcronyms"))}

      <h3 className="nx-glossary-heading">{t("glossary.settings.agentSection")}</h3>
      {check("agent_enabled", t("glossary.settings.agentEnabled"))}
      <label>
        {t("glossary.settings.driver")}
        <select
          value={draft.driver_id ?? ""}
          onChange={(e) => {
            const driverId = e.target.value || undefined;
            setSaved(false);
            setDraft((prev) => ({
              ...prev,
              driver_id: driverId,
              harness_name: driverId === HARNESS_DRIVER_ID ? prev.harness_name : undefined,
            }));
          }}
        >
          <option value="">{t("glossary.settings.driverSelectPlaceholder")}</option>
          {drivers.map((driver) => (
            <option key={driver.driver_id} value={driver.driver_id}>
              {`${driver.display_name} · ${t(AUTH_LAYER_KEYS[driver.capabilities.auth_layer])}`}
              {!driver.availability.available && ` (${t("glossary.settings.driverUnavailable")})`}
            </option>
          ))}
        </select>
      </label>
      {selected && (
        <span className="nx-glossary-badge" data-auth-layer={selected.capabilities.auth_layer}>
          {t(AUTH_LAYER_KEYS[selected.capabilities.auth_layer])}
        </span>
      )}
      <p className="nx-glossary-muted">{t("glossary.settings.authBoundaryHint")}</p>
      <label>
        {t("glossary.settings.modelOverride")}
        <input
          className="mono"
          value={draft.model_override ?? ""}
          placeholder={t("glossary.settings.modelOverridePlaceholder")}
          onChange={(e) => set("model_override", e.target.value)}
        />
      </label>
      <label>
        {t("glossary.settings.harnessName")}
        <input
          className="mono"
          value={isHarness ? (draft.harness_name ?? "") : ""}
          disabled={!isHarness}
          onChange={(e) => set("harness_name", e.target.value)}
        />
      </label>
      {check("auto_cache", t("glossary.settings.autoCache"))}
      <label>
        {t("glossary.settings.maxContextChars")}
        <input
          type="number"
          min={80}
          max={400}
          value={Number.isFinite(draft.max_context_chars) ? draft.max_context_chars : ""}
          onChange={(e) => set("max_context_chars", e.target.valueAsNumber)}
        />
      </label>
      <label>
        {t("glossary.settings.timeoutSecs")}
        <input
          type="number"
          min={5}
          max={60}
          value={Number.isFinite(draft.timeout_secs) ? draft.timeout_secs : ""}
          onChange={(e) => set("timeout_secs", e.target.valueAsNumber)}
        />
      </label>
      <RpcErrorNotice failure={action.failure} />
      <div className="nx-glossary-actions">
        <button type="submit" className="button primary" disabled={action.pending}>
          {t("glossary.settings.save")}
        </button>
        {saved && <span role="status">{t("glossary.settings.saved")}</span>}
      </div>
    </form>
  );
}

function SettingsTab() {
  const { t } = useTranslation();
  const settings = useGlossaryState((s) => s.settings);
  const failure = useGlossaryState((s) => s.settingsFailure);
  const drivers = useCoreState((s) => s.drivers);
  if (!settings) return failure ? <RpcErrorNotice failure={failure} /> : <p>{t("glossary.loading")}</p>;
  return <SettingsForm settings={settings} drivers={drivers} />;
}

type SourceFilter = "all" | GlossaryEntrySource;

const SOURCE_FILTERS: ReadonlyArray<[SourceFilter, string]> = [
  ["all", "glossary.custom.filterAll"],
  ["manual", "glossary.custom.filterManual"],
  ["agent_cache", "glossary.custom.filterAgentCache"],
  ["imported", "glossary.custom.filterImported"],
];

const ENTRY_SOURCE_LABELS: Record<GlossaryEntrySource, string> = {
  manual: "glossary.custom.filterManual",
  agent_cache: "glossary.custom.filterAgentCache",
  imported: "glossary.custom.filterImported",
};

const isCategory = (value: unknown): value is GlossaryCategoryKind =>
  GLOSSARY_CATEGORIES.includes(value as GlossaryCategoryKind);

// サーバー側 upsert 検証と同じ上限（文字数はコードポイント単位）。
const TERM_MAX = 32;
const ALIASES_MAX = 12;
const EXPANSION_MAX = 160;
const SUMMARY_MAX = 600;
const CONTEXT_NOTE_MAX = 300;
const EXTRA_SENSES_MAX = 6;
const CONTROL_CHAR = /\p{Cc}/u;

const INVALID = Symbol("invalid");
type Field<T> = T | typeof INVALID;

/** 省略可能な文字列。空・空白だけなら省略、型違い・上限超過は不正。 */
function optionalText(value: unknown, max: number): Field<string | undefined> {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "string") return INVALID;
  if (!value.trim()) return undefined;
  return [...value].length > max ? INVALID : value;
}

/** 必須の文字列。前後の空白を除いて 1〜`max` 文字。`noControl` なら制御文字（改行を含む）も不正。 */
function requiredText(value: unknown, max: number, noControl = false): Field<string> {
  if (typeof value !== "string") return INVALID;
  const text = value.trim();
  const length = [...text].length;
  return length === 0 || length > max || (noControl && CONTROL_CHAR.test(text)) ? INVALID : text;
}

interface ImportedEntry {
  term: string;
  aliases: string[];
  expansion?: string;
  summary: string;
  context_note?: string;
  category: GlossaryCategoryKind;
  extra_senses: GlossaryExtraSense[];
}

function parseSense(sense: unknown): Field<GlossaryExtraSense> {
  if (!sense || typeof sense !== "object") return INVALID;
  const item = sense as Record<string, unknown>;
  const summary = requiredText(item.summary, SUMMARY_MAX);
  const expansion = optionalText(item.expansion, EXPANSION_MAX);
  if (summary === INVALID || expansion === INVALID) return INVALID;
  return { expansion, summary, category: isCategory(item.category) ? item.category : "custom" };
}

function parseEntry(value: unknown): Field<ImportedEntry> {
  if (!value || typeof value !== "object") return INVALID;
  const item = value as Record<string, unknown>;
  const term = requiredText(item.term, TERM_MAX, true);
  const summary = requiredText(item.summary, SUMMARY_MAX);
  const expansion = optionalText(item.expansion, EXPANSION_MAX);
  const contextNote = optionalText(item.context_note, CONTEXT_NOTE_MAX);
  const rawAliases = item.aliases ?? [];
  const rawSenses = item.extra_senses ?? [];
  if (!Array.isArray(rawAliases) || rawAliases.length > ALIASES_MAX) return INVALID;
  if (!Array.isArray(rawSenses) || rawSenses.length > EXTRA_SENSES_MAX) return INVALID;
  const aliases = rawAliases.map((alias) => requiredText(alias, TERM_MAX, true));
  const senses = rawSenses.map(parseSense);
  if (
    term === INVALID ||
    summary === INVALID ||
    expansion === INVALID ||
    contextNote === INVALID ||
    aliases.includes(INVALID) ||
    senses.includes(INVALID)
  ) {
    return INVALID;
  }
  return {
    term,
    aliases: aliases as string[],
    expansion,
    summary,
    context_note: contextNote,
    category: isCategory(item.category) ? item.category : "custom",
    extra_senses: senses as GlossaryExtraSense[],
  };
}

/** JSON インポートの内容を、サーバー側 upsert と同じ制約で事前に検証する。1 件でも不正・件数超過なら `null`。 */
export function parseGlossaryImport(text: string): ImportedEntry[] | null {
  let data: unknown;
  try {
    data = JSON.parse(text);
  } catch {
    return null;
  }
  const items = Array.isArray(data) ? data : (data as { entries?: unknown } | null)?.entries;
  if (!Array.isArray(items) || items.length === 0 || items.length > IMPORT_MAX_ENTRIES) return null;
  const parsed = items.map(parseEntry);
  return parsed.includes(INVALID) ? null : (parsed as ImportedEntry[]);
}

function exportEntries(entries: readonly GlossaryEntryRecord[], scope: GlossaryScope) {
  const data = entries.map(({ term, aliases, expansion, summary, context_note, category, extra_senses }) => ({
    term,
    aliases,
    expansion,
    summary,
    context_note,
    category,
    extra_senses,
  }));
  const url = URL.createObjectURL(new Blob([JSON.stringify({ entries: data }, null, 2)], { type: "application/json" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = `glossary-${scope}.json`;
  link.click();
  URL.revokeObjectURL(url);
}

interface EditingEntry {
  draft: GlossaryEntryDraft;
  base?: GlossaryEntryRecord;
}

const ALL_SCOPES: readonly GlossaryScope[] = ["global", "project", "workspace", "session"];

function scopeTargetKey(target: GlossaryScopeTarget): string {
  switch (target.scope) {
    case "global":
      return "global";
    case "project":
      return `project:${target.project_id ?? ""}`;
    case "workspace":
      return `workspace:${target.workspace_id ?? ""}`;
    case "session":
      return `session:${target.session_id ?? ""}`;
  }
}

function isTargetComplete(target: GlossaryScopeTarget): boolean {
  switch (target.scope) {
    case "global":
      return true;
    case "project":
      return Boolean(target.project_id);
    case "workspace":
      return Boolean(target.workspace_id);
    case "session":
      return Boolean(target.session_id);
  }
}

function ScopeTargetPicker({
  label,
  value,
  projects,
  workspaces,
  sessions,
  onChange,
}: {
  label: string;
  value: GlossaryScopeTarget;
  projects: readonly ProjectRecord[];
  workspaces: readonly WorkspaceRecord[];
  sessions: readonly SessionSummary[];
  onChange: (next: GlossaryScopeTarget) => void;
}) {
  const { t } = useTranslation();
  const pickScope = (scope: GlossaryScope) => {
    if (scope === "global") onChange({ scope: "global" });
    else if (scope === "project") onChange({ scope: "project", project_id: value.project_id ?? projects[0]?.project_id });
    else if (scope === "workspace")
      onChange({ scope: "workspace", workspace_id: value.workspace_id ?? workspaces[0]?.workspace_id });
    else onChange({ scope: "session", session_id: value.session_id ?? sessions[0]?.session_id });
  };
  return (
    <div className="nx-glossary-form-row">
      <label>
        {label}
        <select aria-label={label} value={value.scope} onChange={(e) => pickScope(e.target.value as GlossaryScope)}>
          {ALL_SCOPES.map((scope) => (
            <option
              key={scope}
              value={scope}
              disabled={
                (scope === "project" && projects.length === 0) ||
                (scope === "workspace" && workspaces.length === 0) ||
                (scope === "session" && sessions.length === 0)
              }
            >
              {glossaryScopeLabel(t, scope)}
            </option>
          ))}
        </select>
      </label>
      {value.scope === "project" && projects.length > 0 && (
        <label>
          {glossaryScopeLabel(t, "project")}
          <select
            aria-label={`${label} (${glossaryScopeLabel(t, "project")})`}
            value={value.project_id ?? ""}
            onChange={(e) => onChange({ scope: "project", project_id: e.target.value || undefined })}
          >
            {projects.map((p) => (
              <option key={p.project_id} value={p.project_id}>
                {p.name}
              </option>
            ))}
          </select>
        </label>
      )}
      {value.scope === "workspace" && workspaces.length > 0 && (
        <label>
          {glossaryScopeLabel(t, "workspace")}
          <select
            aria-label={`${label} (${glossaryScopeLabel(t, "workspace")})`}
            value={value.workspace_id ?? ""}
            onChange={(e) => onChange({ scope: "workspace", workspace_id: e.target.value || undefined })}
          >
            {workspaces.map((w) => (
              <option key={w.workspace_id} value={w.workspace_id}>
                {w.name}
              </option>
            ))}
          </select>
        </label>
      )}
      {value.scope === "session" && sessions.length > 0 && (
        <label>
          {glossaryScopeLabel(t, "session")}
          <select
            aria-label={`${label} (${glossaryScopeLabel(t, "session")})`}
            value={value.session_id ?? ""}
            onChange={(e) => onChange({ scope: "session", session_id: e.target.value || undefined })}
          >
            {sessions.map((s) => (
              <option key={s.session_id} value={s.session_id}>
                {s.title}
              </option>
            ))}
          </select>
        </label>
      )}
    </div>
  );
}

function ScopeImportPanel({
  defaultTarget,
  projects,
  workspaces,
  sessions,
  onImported,
  onClose,
}: {
  defaultTarget: GlossaryScopeTarget;
  projects: readonly ProjectRecord[];
  workspaces: readonly WorkspaceRecord[];
  sessions: readonly SessionSummary[];
  onImported: (message: string) => void;
  onClose: () => void;
}) {
  const { t, i18n } = useTranslation();
  const store = useGlossaryStore();
  const [source, setSource] = useState<GlossaryScopeTarget>(() =>
    defaultTarget.scope === "global"
      ? workspaces[0]
        ? { scope: "workspace", workspace_id: workspaces[0].workspace_id }
        : { scope: "global" }
      : { scope: "global" },
  );
  const [target, setTarget] = useState<GlossaryScopeTarget>(defaultTarget);
  const [policy, setPolicy] = useState<GlossaryConflictPolicy>("skip");
  const [sourceEntries, setSourceEntries] = useState<GlossaryEntryRecord[]>([]);
  const [loadingSource, setLoadingSource] = useState(false);
  const [sourceError, setSourceError] = useState<unknown>(null);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(new Set());
  const action = useAction();

  const sourceKey = scopeTargetKey(source);
  useEffect(() => {
    setSourceEntries([]);
    setSelectedIds(new Set());
    setSourceError(null);
    action.clearError();
    if (!isTargetComplete(source)) {
      setLoadingSource(false);
      return;
    }
    let cancelled = false;
    setLoadingSource(true);
    store
      .listScope(source)
      .then((list) => {
        if (cancelled) return;
        setSourceEntries(list);
        setSelectedIds(new Set(list.map((e) => e.entry_id)));
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          setSourceEntries([]);
          setSelectedIds(new Set());
          setSourceError(err);
        }
      })
      .finally(() => {
        if (!cancelled) setLoadingSource(false);
      });
    return () => {
      cancelled = true;
    };
  }, [store, sourceKey]); // eslint-disable-line react-hooks/exhaustive-deps

  const sameScope = scopeTargetKey(source) === scopeTargetKey(target);
  const allSelected = sourceEntries.length > 0 && selectedIds.size === sourceEntries.length;
  const toggleAll = () => {
    setSelectedIds(allSelected ? new Set() : new Set(sourceEntries.map((e) => e.entry_id)));
  };
  const toggleOne = (id: string) => {
    setSelectedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };
  const runImport = () => {
    if (
      loadingSource ||
      sameScope ||
      !isTargetComplete(source) ||
      !isTargetComplete(target) ||
      selectedIds.size === 0
    ) {
      return;
    }
    void action.run(async () => {
      const result = await store.importScope({
        source,
        target,
        entry_ids: allSelected ? undefined : [...selectedIds],
        conflict_policy: policy,
      });
      onImported(
        t("glossaryV15.importSuccess", {
          imported: result.imported_count,
          overwritten: result.overwritten_count,
          skipped: result.skipped_count,
        }),
      );
      onClose();
    });
  };

  const conflictPolicyLabel = glossaryLanguage(i18n.resolvedLanguage) === "en" ? "Conflict policy" : "競合時の扱い";

  return (
    <section className="nx-glossary-import-panel" aria-label={t("glossaryV15.importScope")}>
      <ScopeTargetPicker
        label={t("glossaryV15.importFrom")}
        value={source}
        projects={projects}
        workspaces={workspaces}
        sessions={sessions}
        onChange={setSource}
      />
      <ScopeTargetPicker
        label={t("glossaryV15.importTo")}
        value={target}
        projects={projects}
        workspaces={workspaces}
        sessions={sessions}
        onChange={(next) => {
          setTarget(next);
          setSelectedIds(new Set(sourceEntries.map((e) => e.entry_id)));
          action.clearError();
        }}
      />
      <div className="nx-glossary-form-row">
        <label>
          {conflictPolicyLabel}
          <select
            aria-label={conflictPolicyLabel}
            value={policy}
            onChange={(e) => setPolicy(e.target.value as GlossaryConflictPolicy)}
          >
            <option value="skip">{t("glossaryV15.conflictSkip")}</option>
            <option value="overwrite">{t("glossaryV15.conflictOverwrite")}</option>
          </select>
        </label>
      </div>
      {loadingSource ? (
        <p className="nx-glossary-muted">{t("glossary.loading")}</p>
      ) : sourceError ? null : sourceEntries.length === 0 ? (
        <p className="nx-glossary-muted">{t("glossary.custom.empty")}</p>
      ) : (
        <div className="nx-glossary-import-list">
          <label className="nx-glossary-import-item">
            <input type="checkbox" checked={allSelected} onChange={toggleAll} />
            <strong>
              {t("glossary.custom.filterAll")} ({selectedIds.size}/{sourceEntries.length})
            </strong>
          </label>
          {sourceEntries.map((entry) => (
            <label key={entry.entry_id} className="nx-glossary-import-item">
              <input
                type="checkbox"
                checked={selectedIds.has(entry.entry_id)}
                onChange={() => toggleOne(entry.entry_id)}
              />
              <span className="mono">{entry.term}</span>
              <span className="nx-glossary-muted">— {entry.summary}</span>
            </label>
          ))}
        </div>
      )}
      <RpcErrorNotice failure={action.failure ?? sourceError} />
      <div className="nx-glossary-actions">
        <button
          type="button"
          className="button primary"
          disabled={
            action.pending ||
            loadingSource ||
            sameScope ||
            !isTargetComplete(source) ||
            !isTargetComplete(target) ||
            selectedIds.size === 0
          }
          onClick={runImport}
        >
          {t("glossaryV15.importRun")}
        </button>
        <button type="button" className="button" onClick={onClose}>
          {t("glossary.custom.cancel")}
        </button>
      </div>
    </section>
  );
}

function CustomTab({
  workspaceId,
  workspaceName,
  projectId,
  sessionId,
  projects,
  workspaces,
  sessions,
  onSelectProject,
  onSelectSession,
  initialDraft,
}: {
  workspaceId: string | null;
  workspaceName: string;
  projectId: string | null;
  sessionId: string | null;
  projects: readonly ProjectRecord[];
  workspaces: readonly WorkspaceRecord[];
  sessions: readonly SessionSummary[];
  onSelectProject: (id: string | null) => void;
  onSelectSession: (id: string | null) => void;
  initialDraft: GlossaryEntryDraft | null;
}) {
  const { t } = useTranslation();
  const store = useGlossaryStore();
  const entries = useGlossaryState((s) => s.entries);
  const loaded = useGlossaryState((s) => s.entriesLoaded);
  const failure = useGlossaryState((s) => s.entriesFailure);
  const [scope, setScope] = useState<GlossaryScope>(initialDraft?.scope ?? (workspaceId ? "workspace" : "global"));
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<SourceFilter>("all");
  const [editing, setEditing] = useState<EditingEntry | null>(initialDraft ? { draft: initialDraft } : null);
  const [showScopeImport, setShowScopeImport] = useState(false);
  const [importMessage, setImportMessage] = useState<{ ok: boolean; text: string } | null>(null);
  const action = useAction();
  const fileRef = useRef<HTMLInputElement>(null);

  const scoped = useMemo(
    () =>
      entries.filter((entry) => {
        switch (scope) {
          case "global":
            return entry.scope === "global";
          case "project":
            return entry.scope === "project" && entry.project_id === projectId;
          case "workspace":
            return entry.scope === "workspace" && entry.workspace_id === workspaceId;
          case "session":
            return entry.scope === "session" && entry.session_id === sessionId;
        }
      }),
    [entries, scope, projectId, workspaceId, sessionId],
  );
  const shown = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return scoped
      .filter((entry) => filter === "all" || entry.source === filter)
      .filter(
        (entry) =>
          !needle ||
          [entry.term, ...entry.aliases, entry.expansion, entry.summary].some((text) =>
            text?.toLowerCase().includes(needle),
          ),
      )
      .sort((a, b) => a.term.localeCompare(b.term));
  }, [scoped, filter, query]);

  const remove = (entry: GlossaryEntryRecord) => {
    if (window.confirm(t("glossary.custom.deleteConfirm", { term: entry.term }))) {
      void action.run(() => store.remove(entry.entry_id));
    }
  };
  const promote = (entry: GlossaryEntryRecord) =>
    void action.run(() =>
      store.upsert(
        upsertParams(
          { ...draftFromEntry(entry), source: "manual" },
          {
            workspaceId: entry.workspace_id ?? workspaceId,
            projectId: entry.project_id ?? projectId,
            sessionId: entry.session_id ?? sessionId,
          },
          entry,
        ),
      ),
    );

  const importFile = (event: ChangeEvent<HTMLInputElement>) => {
    const file = event.target.files?.[0];
    event.target.value = "";
    if (!file) return;
    setImportMessage(null);
    void action.run(async () => {
      const parsed = file.size > IMPORT_MAX_BYTES ? null : parseGlossaryImport(await file.text());
      if (!parsed) {
        setImportMessage({ ok: false, text: t("glossary.custom.importInvalid") });
        return;
      }
      for (const [index, entry] of parsed.entries()) {
        try {
          await store.upsert({
            ...entry,
            scope,
            project_id: scope === "project" ? (projectId ?? undefined) : undefined,
            workspace_id: scope === "workspace" ? (workspaceId ?? undefined) : undefined,
            session_id: scope === "session" ? (sessionId ?? undefined) : undefined,
            source: "imported",
          });
        } catch (err) {
          setImportMessage({
            ok: false,
            text: t("glossary.custom.importPartialFailed", { count: index, total: parsed.length, term: entry.term }),
          });
          throw err;
        }
      }
      setImportMessage({ ok: true, text: t("glossary.custom.importedCount", { count: parsed.length }) });
    });
  };

  if (editing) {
    return (
      <GlossaryEntryForm
        initial={editing.draft}
        workspaceId={workspaceId}
        projectId={projectId}
        sessionId={sessionId}
        base={editing.base}
        lockTerm={editing.base !== undefined}
        onSaved={(entry) => {
          setScope(entry.scope);
          setEditing(null);
        }}
        onCancel={() => setEditing(null)}
      />
    );
  }

  const currentTarget: GlossaryScopeTarget =
    scope === "project"
      ? { scope: "project", project_id: projectId ?? undefined }
      : scope === "workspace"
        ? { scope: "workspace", workspace_id: workspaceId ?? undefined }
        : scope === "session"
          ? { scope: "session", session_id: sessionId ?? undefined }
          : { scope: "global" };

  return (
    <div className="nx-glossary-custom">
      {!workspaceId && <p className="nx-glossary-muted">{t("glossary.custom.noWorkspace")}</p>}
      <div className="rpwa-row">
        <div className="segmented nx-glossary-scope-bar" role="group" aria-label={t("glossary.custom.scopeLabel")}>
          <button
            type="button"
            aria-pressed={scope === "session"}
            disabled={!sessionId && sessions.length === 0}
            onClick={() => {
              if (!sessionId && sessions[0]) onSelectSession(sessions[0].session_id);
              setScope("session");
            }}
          >
            {glossaryScopeLabel(t, "session")}
          </button>
          <button
            type="button"
            aria-pressed={scope === "workspace"}
            disabled={!workspaceId}
            onClick={() => setScope("workspace")}
          >
            {t("glossary.custom.scopeWorkspace", { name: workspaceName })}
          </button>
          <button
            type="button"
            aria-pressed={scope === "project"}
            disabled={!projectId && projects.length === 0}
            onClick={() => {
              if (!projectId && projects[0]) onSelectProject(projects[0].project_id);
              setScope("project");
            }}
          >
            {glossaryScopeLabel(t, "project")}
          </button>
          <button type="button" aria-pressed={scope === "global"} onClick={() => setScope("global")}>
            {t("glossary.custom.scopeGlobal")}
          </button>
        </div>
      </div>
      {scope === "project" && projects.length > 0 && (
        <div className="rpwa-row">
          <select
            aria-label={glossaryScopeLabel(t, "project")}
            value={projectId ?? ""}
            onChange={(e) => onSelectProject(e.target.value || null)}
          >
            {projects.map((p) => (
              <option key={p.project_id} value={p.project_id}>
                {p.name}
              </option>
            ))}
          </select>
        </div>
      )}
      {scope === "session" && sessions.length > 0 && (
        <div className="rpwa-row">
          <select
            aria-label={glossaryScopeLabel(t, "session")}
            value={sessionId ?? ""}
            onChange={(e) => onSelectSession(e.target.value || null)}
          >
            {sessions.map((s) => (
              <option key={s.session_id} value={s.session_id}>
                {s.title}
              </option>
            ))}
          </select>
        </div>
      )}
      <div className="rpwa-row">
        <input
          type="search"
          value={query}
          placeholder={t("glossary.custom.searchPlaceholder")}
          aria-label={t("glossary.custom.searchPlaceholder")}
          onChange={(e) => setQuery(e.target.value)}
        />
        <select
          value={filter}
          aria-label={t("glossary.custom.sourceFilter")}
          onChange={(e) => setFilter(e.target.value as SourceFilter)}
        >
          {SOURCE_FILTERS.map(([value, label]) => (
            <option key={value} value={value}>
              {t(label)}
            </option>
          ))}
        </select>
      </div>
      <div className="rpwa-row">
        <button
          type="button"
          className="button primary"
          onClick={() => setEditing({ draft: emptyDraft("", scope) })}
        >
          {t("glossary.custom.addEntry")}
        </button>
        <button
          type="button"
          className="button"
          aria-expanded={showScopeImport}
          onClick={() => setShowScopeImport((prev) => !prev)}
        >
          {t("glossaryV15.importScope")}
        </button>
        <button type="button" className="button" disabled={scoped.length === 0} onClick={() => exportEntries(scoped, scope)}>
          {t("glossary.custom.exportJson")}
        </button>
        <button type="button" className="button" disabled={action.pending} onClick={() => fileRef.current?.click()}>
          {t("glossary.custom.importJson")}
        </button>
        <input
          ref={fileRef}
          type="file"
          accept="application/json,.json"
          hidden
          data-testid="glossary-import-input"
          onChange={importFile}
        />
      </div>
      {showScopeImport && (
        <ScopeImportPanel
          defaultTarget={currentTarget}
          projects={projects}
          workspaces={workspaces}
          sessions={sessions}
          onImported={(text) => setImportMessage({ ok: true, text })}
          onClose={() => setShowScopeImport(false)}
        />
      )}
      {importMessage && (
        <p className={importMessage.ok ? "nx-glossary-note" : "form-error"} role={importMessage.ok ? "status" : "alert"}>
          {importMessage.text}
        </p>
      )}
      <RpcErrorNotice failure={action.failure ?? failure} />
      {!loaded && !failure ? (
        <p>{t("glossary.loading")}</p>
      ) : shown.length === 0 ? (
        <p className="nx-glossary-muted">{t("glossary.custom.empty")}</p>
      ) : (
        <ul className="rpwa-list">
          {shown.map((entry) => (
            <li key={entry.entry_id}>
              <div>
                <strong className="mono">{entry.term}</strong>
                {entry.expansion && <span className="nx-glossary-muted"> — {entry.expansion}</span>}
                <p className="nx-glossary-summary">{entry.summary}</p>
                <span className="nx-glossary-tag">{glossaryCategoryLabel(t, entry.category)}</span>{" "}
                <span className="nx-glossary-badge" data-entry-source={entry.source}>
                  {t(ENTRY_SOURCE_LABELS[entry.source])}
                </span>
              </div>
              <div className="nx-glossary-actions">
                {entry.source === "agent_cache" && (
                  <button type="button" className="button" disabled={action.pending} onClick={() => promote(entry)}>
                    {t("glossary.custom.promoteToManual")}
                  </button>
                )}
                <button
                  type="button"
                  className="button"
                  onClick={() => setEditing({ draft: draftFromEntry(entry), base: entry })}
                >
                  {t("glossary.custom.edit")}
                </button>
                <button type="button" className="button" disabled={action.pending} onClick={() => remove(entry)}>
                  {t("glossary.custom.delete")}
                </button>
              </div>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function BuiltinTab({ workspaceId, onCopy }: { workspaceId: string | null; onCopy: (draft: GlossaryEntryDraft) => void }) {
  const { t, i18n } = useTranslation();
  const store = useGlossaryStore();
  const builtin = useGlossaryState((s) => s.builtin);
  const [failure, setFailure] = useState<unknown>(null);
  const [query, setQuery] = useState("");
  const [category, setCategory] = useState<GlossaryCategoryKind | undefined>(undefined);
  useEffect(() => {
    store.ensureBuiltin().catch(setFailure);
  }, [store]);
  const language = glossaryLanguage(i18n.resolvedLanguage);
  const shown = useMemo(
    () => (builtin ? searchBuiltinGlossary(builtin.entries, query, { category }) : []),
    [builtin, query, category],
  );
  if (!builtin) return failure ? <RpcErrorNotice failure={failure} /> : <p>{t("glossary.loading")}</p>;
  return (
    <div className="nx-glossary-builtin">
      <input
        type="search"
        value={query}
        placeholder={t("glossary.builtin.searchPlaceholder", { count: builtin.entries.length })}
        aria-label={t("glossary.builtin.searchPlaceholder", { count: builtin.entries.length })}
        onChange={(e) => setQuery(e.target.value)}
      />
      <div className="nx-glossary-chips" role="group" aria-label={t("glossary.custom.categoryLabel")}>
        <button type="button" aria-pressed={category === undefined} onClick={() => setCategory(undefined)}>
          {t("glossary.builtin.allCategories")}
        </button>
        {GLOSSARY_CATEGORIES.filter((c) => c !== "custom").map((c) => (
          <button key={c} type="button" aria-pressed={category === c} onClick={() => setCategory(c)}>
            {glossaryCategoryLabel(t, c)}
          </button>
        ))}
      </div>
      {shown.length === 0 ? (
        <p className="nx-glossary-muted">{t("glossary.builtin.empty")}</p>
      ) : (
        <ul className="rpwa-list">
          {shown.map((entry) => {
            const senses = entry.senses.map((sense) => localizeBuiltinSense(sense, language));
            return (
              <li key={entry.term}>
                <div>
                  <strong className="mono">{entry.term}</strong>
                  {senses.map((sense, index) => (
                    <p key={index} className="nx-glossary-summary">
                      {sense.expansion && <span className="nx-glossary-expansion">{sense.expansion}</span>}
                      {sense.expansion && " — "}
                      {sense.summary}
                    </p>
                  ))}
                </div>
                <button
                  type="button"
                  className="button"
                  disabled={!workspaceId}
                  onClick={() =>
                    onCopy({
                      ...emptyDraft(entry.term, "workspace"),
                      aliases: (entry.aliases ?? []).join(", "),
                      expansion: senses[0].expansion ?? "",
                      summary: senses[0].summary ?? "",
                      category: senses[0].category,
                    })
                  }
                >
                  {t("glossary.builtin.customizeInWorkspace")}
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}

/**
 * 略語アシストの設定・カスタム辞書・内蔵辞書プレビューを 3 タブで扱う遅延チャンクのモーダル。
 * `request.term` があれば辞書タブの追加フォームへ事前入力する。
 */
export default function GlossaryModal({ request, onClose }: { request: GlossaryModalRequest; onClose: () => void }) {
  const { t } = useTranslation();
  const { connection } = useCore();
  const store = useGlossaryStore();
  const workspaceId = useCoreState((s) => s.activeWorkspaceId);
  const workspacesMap = useCoreState((s) => s.workspaces);
  const workspaceOrder = useCoreState((s) => s.workspaceOrder);
  const sessionsMap = useCoreState((s) => s.sessions);
  const workspaceName = workspaceId ? (workspacesMap[workspaceId]?.name ?? "") : "";
  const workspaces = useMemo(
    () => workspaceOrder.map((id) => workspacesMap[id]).filter((w): w is WorkspaceRecord => Boolean(w)),
    [workspaceOrder, workspacesMap],
  );
  const sessions = useMemo(() => Object.values(sessionsMap), [sessionsMap]);
  const [projects, setProjects] = useState<ProjectRecord[]>([]);
  const [projectId, setProjectId] = useState<string | null>(() => store.getState().projectId);
  const [sessionId, setSessionId] = useState<string | null>(() => store.getState().sessionId);
  const initialScopeRef = useRef({
    projectId: store.getState().projectId,
    sessionId: store.getState().sessionId,
  });
  const latestWorkspaceIdRef = useRef(workspaceId);
  latestWorkspaceIdRef.current = workspaceId;

  useEffect(() => {
    const initial = initialScopeRef.current;
    return () => {
      const current = store.getState();
      if (current.projectId !== initial.projectId || current.sessionId !== initial.sessionId) {
        void store.setContext({
          workspaceId: latestWorkspaceIdRef.current,
          projectId: initial.projectId,
          sessionId: initial.sessionId,
        });
      }
    };
  }, [store]);

  useEffect(() => {
    let cancelled = false;
    connection
      .callRpc("project.list")
      .then((res) => {
        if (!cancelled && res && Array.isArray(res.projects)) {
          setProjects(res.projects);
        }
      })
      .catch(() => {
        // 旧テスト環境や project.list 未応答時は空一覧のまま継続する。
      });
    return () => {
      cancelled = true;
    };
  }, [connection]);

  const initialDraft = (req: GlossaryModalRequest) =>
    req.term
      ? {
          ...emptyDraft(req.term, workspaceId ? "workspace" : "global"),
          contextNote: Array.from(req.contextExcerpt?.trim() ?? "").slice(0, CONTEXT_NOTE_MAX).join(""),
        }
      : null;
  const [tab, setTab] = useState(request.tab);
  const [custom, setCustom] = useState(() => ({ seq: 0, draft: initialDraft(request) }));
  const [lastRequest, setLastRequest] = useState(request);
  if (request !== lastRequest) {
    setLastRequest(request);
    setTab(request.tab);
    setCustom((prev) => ({ seq: prev.seq + 1, draft: initialDraft(request) }));
  }
  useEffect(() => {
    void store.ensureSettings();
    void store.setContext({ workspaceId, projectId, sessionId });
  }, [store, workspaceId, projectId, sessionId]);

  return (
    <Modal title={t("glossary.title")} onClose={onClose}>
      <div className="nx-glossary-modal" data-glossary-modal-root="">
        <div className="segmented nx-glossary-tabs" role="tablist" aria-label={t("glossary.title")}>
          {TABS.map((value) => (
            <button
              key={value}
              type="button"
              role="tab"
              aria-selected={tab === value}
              onClick={() => setTab(value)}
            >
              {t(`glossary.tabs.${value}`)}
            </button>
          ))}
        </div>
        <div role="tabpanel" aria-label={t(`glossary.tabs.${tab}`)}>
          {tab === "settings" ? (
            <SettingsTab />
          ) : tab === "custom" ? (
            <CustomTab
              key={custom.seq}
              workspaceId={workspaceId}
              workspaceName={workspaceName}
              projectId={projectId}
              sessionId={sessionId}
              projects={projects}
              workspaces={workspaces}
              sessions={sessions}
              onSelectProject={setProjectId}
              onSelectSession={setSessionId}
              initialDraft={custom.draft}
            />
          ) : (
            <BuiltinTab
              workspaceId={workspaceId}
              onCopy={(draft) => {
                setCustom((prev) => ({ seq: prev.seq + 1, draft }));
                setTab("custom");
              }}
            />
          )}
        </div>
      </div>
    </Modal>
  );
}
