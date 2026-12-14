import type { HarnessConfig, HarnessGetResult, HarnessSaveSource, HarnessSummary, WorkflowRunDetail } from "@nexum/rpc-types";
import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useAction } from "../components/useAction";
import { useCore, useCoreState } from "../core-store";
import {
  ContextAxisForm,
  HooksAxisForm,
  ModelsAxisForm,
  PolicyAxisForm,
  PromptAxisForm,
  ToolsAxisForm,
  WorkflowAxisForm,
} from "./HarnessAxisForms";
import { HarnessPromptInspector } from "./HarnessPromptInspector";
import { HarnessProviderKeys } from "./HarnessProviderKeys";
import { StudioError } from "./StudioError";
import "./harness-studio.css";

const TABS = ["prompt", "context", "tools", "policy", "hooks", "models", "workflow"] as const;
type AxisTab = (typeof TABS)[number];
type EditorMode = "form" | "toml";

/** 選択中ハーネスの編集状態。`config` と `toml` は直近の `harness.save` / `harness.get` で揃えた値から編集する。 */
interface Editor {
  summary: HarnessSummary;
  config: HarnessConfig;
  toml: string;
  dirty: boolean;
  warnings: string[];
}

const ACTIVE_RUN = new Set<WorkflowRunDetail["status"]>(["running", "waiting_gate"]);
const RUN_TONE: Record<WorkflowRunDetail["status"], string> = {
  running: "running",
  waiting_gate: "attention",
  completed: "done",
  failed: "error",
  cancelled: "stopped",
};

function editorFrom(result: HarnessGetResult, warnings: string[] = []): Editor {
  return { summary: result.summary, config: result.config, toml: result.raw_toml, dirty: false, warnings };
}

/** 全軸から役割名を集める。Prompt Inspector とステージ入力の候補に使う。 */
function collectRoles(config: HarnessConfig): string[] {
  const roles = new Set([
    ...Object.keys(config.prompt.roles),
    ...Object.keys(config.tools.roles),
    ...Object.keys(config.models.roles),
    ...(config.workflow?.stages.flatMap((stage) => (stage.role ? [stage.role] : [])) ?? []),
  ]);
  return [...roles].sort();
}

function HarnessList({
  harnesses,
  selected,
  disabled,
  onSelect,
}: {
  harnesses: HarnessSummary[];
  selected: string | null;
  disabled: boolean;
  onSelect: (name: string) => void;
}) {
  const { t } = useTranslation();
  return (
    <ul className="hs-harnesses" aria-label={t("harness.list")}>
      {harnesses.map((harness) => (
        <li key={harness.name}>
          <button
            type="button"
            className="hs-harness"
            aria-current={harness.name === selected}
            disabled={disabled}
            onClick={() => onSelect(harness.name)}
          >
            <span className="hs-harness-title">
              <span>{harness.display_name || harness.name}</span>
              <span className={harness.scope === "builtin" ? "tag" : "tag accent"}>{t(`harness.scope.${harness.scope}`)}</span>
            </span>
            <span className="hs-harness-sub mono">
              {harness.name}
              {harness.has_workflow && <span className="tag">{t("harness.hasWorkflow")}</span>}
            </span>
          </button>
        </li>
      ))}
    </ul>
  );
}

function WorkflowRuns({ runs }: { runs: WorkflowRunDetail[] }) {
  const { t, i18n } = useTranslation();
  const { store } = useCore();
  const action = useAction();
  if (runs.length === 0) return <p className="hs-hint hs-pad">{t("workflow.noRuns")}</p>;
  return (
    <>
      <StudioError failure={action.failure} />
      <ul className="hs-runs">
        {runs.slice(0, 8).map((run) => (
          <li key={run.workflow_run_id} className="hs-run" data-tone={RUN_TONE[run.status]}>
            <button type="button" className="hs-run-main" onClick={() => store.setActiveView("canvas")}>
              <span className="hs-run-title">
                <span className="tone-dot" data-tone={RUN_TONE[run.status]} aria-hidden="true" />
                {run.display_name || run.workflow_id}
              </span>
              <span className="hs-hint">
                {t(`workflow.status.${run.status}`)} · {new Date(run.created_at_ms).toLocaleTimeString(i18n.resolvedLanguage)}
              </span>
            </button>
            {ACTIVE_RUN.has(run.status) && (
              <button
                type="button"
                className="icon-button ghost"
                aria-label={t("workflow.cancel", { name: run.display_name || run.workflow_id })}
                title={t("workflow.cancel", { name: run.display_name || run.workflow_id })}
                disabled={action.pending}
                onClick={() => void action.run(() => store.cancelWorkflow(run.workflow_run_id))}
              >
                <Icon name="stop" />
              </button>
            )}
          </li>
        ))}
      </ul>
    </>
  );
}

function WorkflowLaunchBar({ workspaceId, harnessName, dirty }: { workspaceId: string; harnessName: string; dirty: boolean }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const [goal, setGoal] = useState("");
  const action = useAction();
  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const ok = await action.run(() =>
      store.runWorkflow({ workspace_id: workspaceId, harness_name: harnessName, goal_prompt: goal.trim() }),
    );
    if (ok) {
      setGoal("");
      store.setActiveView("canvas");
    }
  };
  return (
    <form className="hs-launch" onSubmit={submit}>
      <label className="hs-field" data-wide="true">
        <span className="hs-label">{t("workflow.goal")}</span>
        <textarea
          rows={2}
          value={goal}
          placeholder={t("workflow.goalPlaceholder")}
          onChange={(e) => setGoal(e.target.value)}
        />
      </label>
      <div className="hs-launch-actions">
        {dirty && <span className="hs-hint">{t("workflow.saveFirst")}</span>}
        <button type="submit" className="button primary" disabled={action.pending || dirty || !goal.trim()}>
          <Icon name="send" />
          {t("workflow.run")}
        </button>
      </div>
      <StudioError failure={action.failure} />
    </form>
  );
}

/**
 * ハーネス 7 軸の GUI エディタ。左に一覧とプロバイダキー、中央にフォーム / TOML、右に Prompt Inspector を置く。
 *
 * フォームと TOML の相互変換・検証は `harness.save({ validate_only: true })` に任せ、
 * 通信中は編集欄を無効化して応答で編集内容を上書きしない。
 */
export default function HarnessStudioView({ workspaceId }: { workspaceId: string }) {
  const { t } = useTranslation();
  const { store } = useCore();
  const harnesses = useCoreState((s) => s.harnessesByWorkspace[workspaceId]);
  const workspaceRoot = useCoreState((s) => s.workspaces[workspaceId]?.root_path);
  const providers = useCoreState((s) => s.providerPresets);
  const drivers = useCoreState((s) => s.drivers);
  const runs = useCoreState((s) => s.workflowRunsByWorkspace[workspaceId]);
  const [listFailure, setListFailure] = useState<unknown>(null);
  const [keysLoaded, setKeysLoaded] = useState(false);
  const [keysFailure, setKeysFailure] = useState<unknown>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const [editor, setEditor] = useState<Editor | null>(null);
  const [mode, setMode] = useState<EditorMode>("form");
  const [tab, setTab] = useState<AxisTab>("prompt");
  const [notice, setNotice] = useState<"validated" | "saved" | null>(null);
  const [copyName, setCopyName] = useState("");
  const [loading, setLoading] = useState(false);
  const [loadFailure, setLoadFailure] = useState<unknown>(null);
  /** 読込要求の世代。古い `harness.get` 応答と、切替前に始めた保存・検証の応答を捨てる。 */
  const loadSeqRef = useRef(0);
  const sync = useAction();

  useEffect(() => {
    let cancelled = false;
    store.loadHarnesses(workspaceId).catch((err: unknown) => {
      if (!cancelled) setListFailure(err);
    });
    store.loadProviderKeys().then(
      () => {
        if (!cancelled) setKeysLoaded(true);
      },
      (err: unknown) => {
        if (!cancelled) setKeysFailure(err);
      },
    );
    void store.refreshWorkflowRuns(workspaceId).catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [store, workspaceId]);

  const open = (name: string) => {
    const seq = ++loadSeqRef.current;
    setSelected(name);
    setNotice(null);
    setLoadFailure(null);
    setLoading(true);
    sync.clearError();
    store.loadHarness(workspaceId, name).then(
      (result) => {
        if (seq !== loadSeqRef.current) return;
        setEditor(editorFrom(result));
        setLoading(false);
      },
      (err: unknown) => {
        if (seq !== loadSeqRef.current) return;
        setEditor(null);
        setLoadFailure(err);
        setLoading(false);
      },
    );
  };

  // 未選択のまま一覧が届いたら先頭を開く。
  useEffect(() => {
    if (selected === null && harnesses && harnesses.length > 0) open(harnesses[0].name);
  }, [harnesses]);

  const select = (name: string) => {
    if (name === selected) return;
    if (editor?.dirty && !window.confirm(t("harness.discardConfirm"))) return;
    open(name);
  };

  const edit = (patch: Partial<Editor>) => {
    setNotice(null);
    setEditor((prev) => (prev ? { ...prev, ...patch, dirty: true } : prev));
  };
  const editConfig = (config: HarnessConfig) => edit({ config });

  const source = (current: Editor): HarnessSaveSource =>
    mode === "form" ? { kind: "config", config: current.config } : { kind: "raw_toml", raw_toml: current.toml };

  /** 現在のモードの内容を Rust 側で正規化し、成功したときだけ `nextMode` へ移る。 */
  const syncEditor = (validateOnly: boolean, nextMode: EditorMode) => {
    if (!editor) return;
    const current = editor;
    const seq = loadSeqRef.current;
    void sync.run(async () => {
      const result = await store.saveHarness({
        workspace_id: workspaceId,
        name: current.summary.name,
        source: source(current),
        validate_only: validateOnly,
      });
      if (seq !== loadSeqRef.current) return;
      setEditor((prev) => (prev?.summary.name !== current.summary.name ? prev : {
        summary: validateOnly ? current.summary : result.summary,
        config: result.config,
        toml: result.raw_toml,
        warnings: result.warnings,
        dirty: validateOnly && current.dirty,
      }));
      setMode(nextMode);
      setNotice(validateOnly ? "validated" : "saved");
    });
  };

  const switchMode = (next: EditorMode) => {
    if (!editor || next === mode) return;
    // 未編集なら `config` と `toml` は同じ応答由来なので変換は不要。
    if (!editor.dirty) setMode(next);
    else syncEditor(true, next);
  };

  const duplicate = (event: FormEvent) => {
    event.preventDefault();
    if (!editor) return;
    const name = copyName.trim();
    const config = { ...editor.config, name, display_name: `${editor.config.display_name} (copy)` };
    void sync.run(async () => {
      const result = await store.saveHarness({ workspace_id: workspaceId, name, source: { kind: "config", config }, validate_only: false });
      loadSeqRef.current++;
      setSelected(name);
      setLoading(false);
      setLoadFailure(null);
      setEditor({ summary: result.summary, config: result.config, toml: result.raw_toml, warnings: result.warnings, dirty: false });
      setNotice("saved");
      setCopyName("");
    });
  };

  const remove = () => {
    if (!editor || editor.summary.scope === "builtin") return;
    const { name } = editor.summary;
    if (!window.confirm(t("harness.deleteConfirm", { name }))) return;
    void sync.run(async () => {
      await store.deleteHarness({ workspace_id: workspaceId, name });
      if (store.getState().harnessesByWorkspace[workspaceId]?.some((h) => h.name === name)) {
        open(name);
      } else {
        loadSeqRef.current++;
        setLoading(false);
        setSelected(null);
        setEditor(null);
      }
    });
  };

  const roles = useMemo(() => (editor ? collectRoles(editor.config) : []), [editor]);
  const harnessNames = useMemo(() => (harnesses ?? []).map((h) => h.name), [harnesses]);
  const driverIds = useMemo(() => drivers.map((d) => d.driver_id), [drivers]);
  const isBuiltin = editor?.summary.scope === "builtin";
  const tomlDirty = mode === "toml" && Boolean(editor?.dirty);
  const busy = sync.pending || loading;

  return (
    <div className="harness-studio" data-harness-studio-root="true">
      <aside className="hs-pane hs-sidebar">
        <section className="hs-section" aria-labelledby="hs-list-title">
          <header className="hs-section-header">
            <h2 id="hs-list-title">{t("harness.list")}</h2>
            <button
              type="button"
              className="icon-button ghost"
              aria-label={t("harness.reload")}
              title={t("harness.reload")}
              onClick={() => {
                setListFailure(null);
                store.loadHarnesses(workspaceId).catch(setListFailure);
              }}
            >
              <Icon name="refresh" />
            </button>
          </header>
          <StudioError failure={listFailure} />
          {!harnesses ? (
            !listFailure && <p className="hs-hint hs-pad">{t("harness.loading")}</p>
          ) : harnesses.length === 0 ? (
            <p className="hs-hint hs-pad">{t("harness.empty")}</p>
          ) : (
            <HarnessList harnesses={harnesses} selected={selected} disabled={sync.pending} onSelect={select} />
          )}
          {editor && (
            <div className="hs-actions">
              {isBuiltin && (
                <button type="button" className="button" disabled={busy} onClick={() => syncEditor(false, mode)}>
                  {t("harness.createOverride")}
                </button>
              )}
              <button
                type="button"
                className="button"
                disabled={busy || isBuiltin}
                title={isBuiltin ? t("harness.builtinDeleteDisabled") : undefined}
                onClick={remove}
              >
                <Icon name="trash" />
                {t("harness.delete")}
              </button>
              <form className="hs-add-row" onSubmit={duplicate}>
                <input
                  className="mono"
                  aria-label={t("harness.duplicateName")}
                  placeholder={t("harness.duplicateName")}
                  value={copyName}
                  onChange={(e) => setCopyName(e.target.value)}
                />
                <button
                  type="submit"
                  className="button"
                  disabled={busy || !copyName.trim() || tomlDirty}
                  title={tomlDirty ? t("harness.duplicateNeedsSync") : undefined}
                >
                  {t("harness.duplicate")}
                </button>
              </form>
            </div>
          )}
        </section>
        <section className="hs-section" aria-labelledby="hs-runs-title">
          <header className="hs-section-header">
            <h2 id="hs-runs-title">{t("workflow.recentRuns")}</h2>
          </header>
          <WorkflowRuns runs={runs ?? []} />
        </section>
        <HarnessProviderKeys loaded={keysLoaded} loadFailure={keysFailure} />
      </aside>

      <main className="hs-pane hs-editor">
        {!editor ? (
          <div className="panel-placeholder">
            <StudioError failure={loadFailure} />
            <h2>{loading ? t("harness.loading") : t("harness.noSelectionTitle")}</h2>
            {!loading && <p className="muted">{t("harness.noSelectionBody")}</p>}
          </div>
        ) : (
          <>
            <header className="hs-editor-header">
              <div className="hs-editor-title">
                <h2>{editor.config.display_name || editor.summary.name}</h2>
                <span className="mono hs-hint">{editor.summary.file_path ?? editor.summary.name}</span>
                {editor.dirty && <span className="tag" data-tone="attention">{t("harness.dirty")}</span>}
              </div>
              <div className="hs-editor-actions">
                <div className="segmented" role="group" aria-label={t("harness.mode.label")}>
                  {(["form", "toml"] as const).map((m) => (
                    <button key={m} type="button" aria-pressed={mode === m} disabled={busy} onClick={() => switchMode(m)}>
                      {t(`harness.mode.${m}`)}
                    </button>
                  ))}
                </div>
                <button type="button" className="button" disabled={busy} onClick={() => syncEditor(true, mode)}>
                  {t("harness.validate")}
                </button>
                <button
                  type="button"
                  className="button primary"
                  disabled={busy || (!editor.dirty && !isBuiltin)}
                  onClick={() => syncEditor(false, mode)}
                >
                  {t(isBuiltin ? "harness.saveOverride" : "harness.save")}
                </button>
              </div>
            </header>
            <div className="hs-status" aria-live="polite">
              {sync.pending && <span className="hs-hint">{t("harness.syncing")}</span>}
              {notice && !sync.pending && <span className="hs-ok">{t(`harness.notice.${notice}`)}</span>}
            </div>
            <StudioError failure={sync.failure ?? loadFailure} />
            {editor.warnings.length > 0 && (
              <ul className="hs-warnings" aria-label={t("harness.warnings")}>
                {editor.warnings.map((warning) => (
                  <li key={warning}>{warning}</li>
                ))}
              </ul>
            )}
            <fieldset className="hs-editor-body" disabled={busy}>
              {mode === "toml" ? (
                <textarea
                  className="hs-toml mono"
                  aria-label={t("harness.mode.tomlSource")}
                  spellCheck={false}
                  value={editor.toml}
                  onChange={(e) => edit({ toml: e.target.value })}
                />
              ) : (
                <>
                  <div className="hs-meta hs-grid">
                    <label className="hs-field">
                      <span className="hs-label">{t("harness.meta.displayName")}</span>
                      <input
                        value={editor.config.display_name}
                        onChange={(e) => editConfig({ ...editor.config, display_name: e.target.value })}
                      />
                    </label>
                    <label className="hs-field" data-wide="true">
                      <span className="hs-label">{t("harness.meta.description")}</span>
                      <textarea
                        rows={2}
                        value={editor.config.description}
                        onChange={(e) => editConfig({ ...editor.config, description: e.target.value })}
                      />
                    </label>
                  </div>
                  <div className="hs-tabs" role="tablist" aria-label={t("harness.tabs.label")}>
                    {TABS.map((id) => (
                      <button
                        key={id}
                        type="button"
                        role="tab"
                        id={`hs-tab-${id}`}
                        aria-selected={tab === id}
                        aria-controls="hs-tabpanel"
                        onClick={() => setTab(id)}
                      >
                        {t(`harness.tabs.${id}`)}
                      </button>
                    ))}
                  </div>
                  <div className="hs-tabpanel" role="tabpanel" id="hs-tabpanel" aria-labelledby={`hs-tab-${tab}`}>
                    {tab === "prompt" && (
                      <PromptAxisForm value={editor.config.prompt} roles={roles} workspaceRoot={workspaceRoot} onChange={(prompt) => editConfig({ ...editor.config, prompt })} />
                    )}
                    {tab === "context" && (
                      <ContextAxisForm value={editor.config.context} workspaceRoot={workspaceRoot} onChange={(context) => editConfig({ ...editor.config, context })} />
                    )}
                    {tab === "tools" && (
                      <ToolsAxisForm value={editor.config.tools} roles={roles} workspaceRoot={workspaceRoot} onChange={(tools) => editConfig({ ...editor.config, tools })} />
                    )}
                    {tab === "policy" && (
                      <PolicyAxisForm value={editor.config.policy} onChange={(policy) => editConfig({ ...editor.config, policy })} />
                    )}
                    {tab === "hooks" && (
                      <HooksAxisForm value={editor.config.hooks} workspaceRoot={workspaceRoot} onChange={(hooks) => editConfig({ ...editor.config, hooks })} />
                    )}
                    {tab === "models" && (
                      <ModelsAxisForm
                        value={editor.config.models}
                        providers={providers}
                        roles={roles}
                        onChange={(models) => editConfig({ ...editor.config, models })}
                      />
                    )}
                    {tab === "workflow" && (
                      <WorkflowAxisForm
                        value={editor.config.workflow}
                        drivers={driverIds}
                        harnesses={harnessNames}
                        roles={roles}
                        onChange={(workflow) => editConfig({ ...editor.config, workflow })}
                      />
                    )}
                  </div>
                </>
              )}
            </fieldset>
            {(editor.config.workflow || editor.summary.has_workflow) && (
              <WorkflowLaunchBar key={editor.summary.name} workspaceId={workspaceId} harnessName={editor.summary.name} dirty={editor.dirty} />
            )}
          </>
        )}
      </main>

      <HarnessPromptInspector workspaceId={workspaceId} config={editor?.config ?? null} roles={roles} />
    </div>
  );
}
