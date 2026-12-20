import type { HarnessConfig, HarnessGetResult, HarnessSaveSource, HarnessSummary, WorkflowRunDetail } from "@nexum/rpc-types";
import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { ModelIcon } from "../components/ModelIcon";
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

/** フォームで編集する 7 軸のタブ。 */
const FORM_TABS = ["prompt", "context", "tools", "policy", "hooks", "models", "workflow"] as const;
const SETTINGS_TABS = [...FORM_TABS, "toml"] as const;
const TOOL_TABS = ["inspector", "keys", "runs"] as const;
type StudioTab = (typeof SETTINGS_TABS)[number] | (typeof TOOL_TABS)[number];
type EditorMode = "form" | "toml";

const TAB_LABELS: Record<StudioTab, string> = {
  prompt: "harness.tabs.prompt",
  context: "harness.tabs.context",
  tools: "harness.tabs.tools",
  policy: "harness.tabs.policy",
  hooks: "harness.tabs.hooks",
  models: "harness.tabs.models",
  workflow: "harness.tabs.workflow",
  toml: "harnessStudioV15.tabToml",
  inspector: "harnessStudioV15.tabPromptInspector",
  keys: "harnessStudioV15.tabProviderKeys",
  runs: "harnessStudioV15.tabWorkflowRuns",
};

/** タブが要求する編集モード。ツール・管理タブは現在のモードを保つ。 */
function tabMode(tab: StudioTab, current: EditorMode): EditorMode {
  if (tab === "toml") return "toml";
  return (FORM_TABS as readonly string[]).includes(tab) ? "form" : current;
}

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

function WorkflowRuns({ runs }: { runs: WorkflowRunDetail[] }) {
  const { t, i18n } = useTranslation();
  const { store } = useCore();
  const action = useAction();
  if (runs.length === 0) return <p className="hs-hint">{t("workflow.noRuns")}</p>;
  return (
    <>
      <StudioError failure={action.failure} />
      <ul className="hs-runs">
        {runs.map((run) => (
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

/** 主モデル・圧縮モデル・役割別ルートをアイコン付きで一覧する。 */
function ModelRouteList({ models }: { models: HarnessConfig["models"] }) {
  const { t } = useTranslation();
  const routes = [
    { key: "primary", name: "primary", route: models.primary },
    ...(models.compactor ? [{ key: "compactor", name: "compactor", route: models.compactor }] : []),
    ...Object.entries(models.roles).map(([name, route]) => ({ key: `role:${name}`, name, route })),
  ];
  return (
    <ul className="hs-model-routes" aria-label={t("harness.tabs.models")}>
      {routes.map(({ key, name, route }) => (
        <li key={key} className="hs-model-route">
          <ModelIcon provider={route.provider_id} model={route.model_id} size={18} />
          <span className="hs-label">{name}</span>
          <span className="mono">
            {route.provider_id}/{route.model_id}
          </span>
          {route.reasoning_effort && <span className="tag">{route.reasoning_effort}</span>}
        </li>
      ))}
    </ul>
  );
}

function NavTabs({
  label,
  tabs,
  current,
  disabled,
  badges,
  onSelect,
}: {
  label: string;
  tabs: readonly StudioTab[];
  current: StudioTab;
  disabled: boolean;
  badges?: Partial<Record<StudioTab, number>>;
  onSelect: (tab: StudioTab) => void;
}) {
  const { t } = useTranslation();
  return (
    <section className="hs-nav-section">
      <h2 className="hs-nav-heading">{label}</h2>
      <div className="hs-nav-tabs" role="tablist" aria-orientation="vertical" aria-label={label}>
        {tabs.map((id) => (
          <button
            key={id}
            type="button"
            role="tab"
            id={`hs-tab-${id}`}
            aria-selected={current === id}
            aria-controls="hs-tabpanel"
            disabled={disabled}
            onClick={() => onSelect(id)}
          >
            <span>{t(TAB_LABELS[id])}</span>
            {Boolean(badges?.[id]) && <span className="tag accent">{badges?.[id]}</span>}
          </button>
        ))}
      </div>
    </section>
  );
}

/**
 * ハーネス 7 軸の GUI エディタ。左の縦タブで設定 8 タブ（7 軸 + TOML）とツール・管理 3 タブを切り替え、
 * 右の単一ペインに選んだタブだけを表示する。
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
  const [tab, setTab] = useState<StudioTab>("prompt");
  const [notice, setNotice] = useState<"validated" | "saved" | null>(null);
  const [duplicating, setDuplicating] = useState(false);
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

  /** 現在のモードの内容を Rust 側で正規化し、成功したときだけ `nextTab`（とその編集モード）へ移る。 */
  const syncEditor = (validateOnly: boolean, nextTab: StudioTab) => {
    if (!editor || loading) return;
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
      setMode(tabMode(nextTab, mode));
      setTab(nextTab);
      setNotice(validateOnly ? "validated" : "saved");
    });
  };

  /** フォーム系と TOML の間を移るときは、未保存の編集を検証・変換してから移る。 */
  const navigate = (next: StudioTab) => {
    if (next === tab) return;
    const nextMode = tabMode(next, mode);
    // 未編集なら `config` と `toml` は同じ応答由来なので変換は不要。
    if (nextMode === mode || !editor?.dirty) {
      setMode(nextMode);
      setTab(next);
    } else {
      syncEditor(true, next);
    }
  };

  const duplicate = (event: FormEvent) => {
    event.preventDefault();
    if (!editor) return;
    const name = copyName.trim();
    if (!name || tomlDirty) return;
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
      setDuplicating(false);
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
  const activeRuns = useMemo(() => (runs ?? []).filter((run) => ACTIVE_RUN.has(run.status)).length, [runs]);
  const isBuiltin = editor?.summary.scope === "builtin";
  const tomlDirty = mode === "toml" && Boolean(editor?.dirty);
  const busy = sync.pending || loading;
  const hasWorkflow = Boolean(editor && (editor.config.workflow || editor.summary.has_workflow));
  const launchBar = editor && hasWorkflow && (
    <WorkflowLaunchBar key={editor.summary.name} workspaceId={workspaceId} harnessName={editor.summary.name} dirty={editor.dirty} />
  );

  const renderSettings = (current: Editor) => {
    const { config } = current;
    switch (tab) {
      case "prompt":
        return (
          <>
            <div className="hs-grid">
              <label className="hs-field">
                <span className="hs-label">{t("harness.meta.displayName")}</span>
                <input value={config.display_name} onChange={(e) => editConfig({ ...config, display_name: e.target.value })} />
              </label>
              <label className="hs-field" data-wide="true">
                <span className="hs-label">{t("harness.meta.description")}</span>
                <textarea rows={2} value={config.description} onChange={(e) => editConfig({ ...config, description: e.target.value })} />
              </label>
            </div>
            <PromptAxisForm value={config.prompt} roles={roles} workspaceRoot={workspaceRoot} onChange={(prompt) => editConfig({ ...config, prompt })} />
          </>
        );
      case "context":
        return <ContextAxisForm value={config.context} workspaceRoot={workspaceRoot} onChange={(context) => editConfig({ ...config, context })} />;
      case "tools":
        return <ToolsAxisForm value={config.tools} roles={roles} workspaceRoot={workspaceRoot} onChange={(tools) => editConfig({ ...config, tools })} />;
      case "policy":
        return <PolicyAxisForm value={config.policy} onChange={(policy) => editConfig({ ...config, policy })} />;
      case "hooks":
        return <HooksAxisForm value={config.hooks} workspaceRoot={workspaceRoot} onChange={(hooks) => editConfig({ ...config, hooks })} />;
      case "models":
        return (
          <>
            <ModelRouteList models={config.models} />
            <ModelsAxisForm value={config.models} providers={providers} roles={roles} onChange={(models) => editConfig({ ...config, models })} />
          </>
        );
      case "workflow":
        return (
          <WorkflowAxisForm
            value={config.workflow}
            drivers={driverIds}
            harnesses={harnessNames}
            roles={roles}
            onChange={(workflow) => editConfig({ ...config, workflow })}
          />
        );
      case "toml":
        return (
          <textarea
            className="hs-toml mono"
            aria-label={t("harness.mode.tomlSource")}
            spellCheck={false}
            value={current.toml}
            onChange={(e) => edit({ toml: e.target.value })}
          />
        );
      default:
        return null;
    }
  };

  const renderPanel = () => {
    if (tab === "inspector") return <HarnessPromptInspector workspaceId={workspaceId} config={editor?.config ?? null} roles={roles} />;
    if (tab === "keys") return <HarnessProviderKeys loaded={keysLoaded} loadFailure={keysFailure} />;
    if (tab === "runs") {
      return (
        <section className="hs-panel" aria-labelledby="hs-runs-title">
          <h3 id="hs-runs-title" className="hs-panel-title">
            {t("workflow.recentRuns")}
          </h3>
          {launchBar}
          <WorkflowRuns runs={runs ?? []} />
        </section>
      );
    }
    if (!editor) {
      return (
        <div className="panel-placeholder">
          <StudioError failure={loadFailure} />
          <h2>{loading ? t("harness.loading") : t("harness.noSelectionTitle")}</h2>
          {!loading && <p className="muted">{t("harness.noSelectionBody")}</p>}
        </div>
      );
    }
    return (
      <>
        <fieldset className="hs-editor-body" disabled={busy}>
          {renderSettings(editor)}
        </fieldset>
        {tab === "workflow" && launchBar}
      </>
    );
  };

  return (
    <div className="harness-studio" data-harness-studio-root="true">
      <aside className="hs-nav">
        <div className="hs-nav-picker">
          <div className="hs-nav-picker-row">
            <select
              aria-label={t("harness.list")}
              value={selected ?? ""}
              disabled={sync.pending || !harnesses || harnesses.length === 0}
              onChange={(e) => select(e.target.value)}
            >
              {selected === null && <option value="">{t(harnesses ? "harness.empty" : "harness.loading")}</option>}
              {(harnesses ?? []).map((harness) => (
                <option key={harness.name} value={harness.name}>
                  {harness.display_name || harness.name} [{t(`harness.scope.${harness.scope}`)}]
                </option>
              ))}
            </select>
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
          </div>
          {editor && (
            <div className="hs-nav-badges">
              <span className={isBuiltin ? "tag" : "tag accent"}>{t(`harness.scope.${editor.summary.scope}`)}</span>
              {editor.summary.has_workflow && <span className="tag">{t("harness.hasWorkflow")}</span>}
            </div>
          )}
          <StudioError failure={listFailure} />
          {editor && (
            <div className="hs-actions">
              {isBuiltin && (
                <button
                  type="button"
                  className="button"
                  title={t("harness.createOverride")}
                  disabled={busy}
                  onClick={() => syncEditor(false, tab)}
                >
                  {t("harnessStudioV15.overrideBuiltin")}
                </button>
              )}
              <button type="button" className="button" aria-expanded={duplicating} disabled={busy} onClick={() => setDuplicating((v) => !v)}>
                {t("harnessStudioV15.duplicate")}
              </button>
              <button
                type="button"
                className="button"
                disabled={busy || isBuiltin}
                title={isBuiltin ? t("harness.builtinDeleteDisabled") : undefined}
                onClick={remove}
              >
                <Icon name="trash" />
                {t("harnessStudioV15.deleteHarness")}
              </button>
              {duplicating && (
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
              )}
            </div>
          )}
        </div>
        <NavTabs label={t("harnessStudioV15.sectionSettings")} tabs={SETTINGS_TABS} current={tab} disabled={busy} onSelect={navigate} />
        <NavTabs
          label={t("harnessStudioV15.sectionTools")}
          tabs={TOOL_TABS}
          current={tab}
          disabled={busy}
          badges={{ runs: activeRuns }}
          onSelect={navigate}
        />
      </aside>

      <main className="hs-main">
        {editor && (
          <header className="hs-main-header">
            <div className="hs-editor-title">
              <h2>{editor.config.display_name || editor.summary.name}</h2>
              <span className="mono hs-hint">{editor.summary.file_path ?? editor.summary.name}</span>
              {editor.dirty && (
                <span className="tag" data-tone="attention" title={t("harnessStudioV15.unsavedChanges")}>
                  {t("harness.dirty")}
                </span>
              )}
            </div>
            <div className="hs-editor-actions">
              <button type="button" className="button" disabled={busy} onClick={() => syncEditor(true, tab)}>
                {t("harness.validate")}
              </button>
              <button
                type="button"
                className="button primary"
                disabled={busy || (!editor.dirty && !isBuiltin)}
                onClick={() => syncEditor(false, tab)}
              >
                {t(isBuiltin ? "harness.saveOverride" : "harness.save")}
              </button>
            </div>
          </header>
        )}
        {editor && (
          <>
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
          </>
        )}
        <div className="hs-tabpanel" role="tabpanel" id="hs-tabpanel" aria-labelledby={`hs-tab-${tab}`}>
          {renderPanel()}
        </div>
      </main>
    </div>
  );
}
