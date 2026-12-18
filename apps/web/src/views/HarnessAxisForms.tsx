import type {
  BuiltinToolKind,
  ContextAxisConfig,
  HookEventKind,
  HookSpec,
  HooksAxisConfig,
  McpServerConfig,
  ModelRouteSpec,
  ModelsAxisConfig,
  PolicyAxisConfig,
  PolicyDecision,
  PolicyRule,
  PolicyTargetKind,
  PromptAxisConfig,
  ProviderPresetDescriptor,
  ReasoningEffort,
  RolePromptOverride,
  RoleToolsOverride,
  ToolsAxisConfig,
  WorkflowAxisConfig,
  WorkflowStageSpec,
} from "@nexum/rpc-types";
import { useEffect, useId, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { PathPickerInput } from "../components/PathPickerInput";

export const BUILTIN_TOOLS: BuiltinToolKind[] = [
  "fs_read",
  "fs_edit",
  "fs_list",
  "code_search",
  "shell_exec",
  "ask_user",
  "inbox_task",
  "subagent_spawn",
];
const HOOK_EVENTS: HookEventKind[] = [
  "on_session_start",
  "pre_model_call",
  "pre_tool_use",
  "post_tool_use",
  "pre_compact",
  "on_stop_check",
];
const DECISIONS: PolicyDecision[] = ["allow", "ask", "deny"];
const TARGET_KINDS: PolicyTargetKind[] = ["any", "local", "ssh_lease"];
const EFFORTS: ReasoningEffort[] = ["low", "medium", "high"];

/** 空文字を「未設定」として扱う。 */
const opt = (value: string): string | undefined => (value === "" ? undefined : value);

// --- 入力部品 -------------------------------------------------------------------

function Field({ label, hint, wide, children }: { label: string; hint?: string; wide?: boolean; children: ReactNode }) {
  return (
    <label className="hs-field" data-wide={wide || undefined}>
      <span className="hs-label">{label}</span>
      {children}
      {hint && <span className="hs-hint">{hint}</span>}
    </label>
  );
}

function TextInput({
  label,
  value,
  onChange,
  mono,
  list,
  placeholder,
  wide,
}: {
  label: string;
  value: string | undefined;
  onChange: (value: string) => void;
  mono?: boolean;
  list?: string;
  placeholder?: string;
  wide?: boolean;
}) {
  return (
    <Field label={label} wide={wide}>
      <input
        className={mono ? "mono" : undefined}
        value={value ?? ""}
        list={list}
        placeholder={placeholder}
        onChange={(e) => onChange(e.target.value)}
      />
    </Field>
  );
}

const PROMPT_FILTERS = [{ name: "Prompt Files", extensions: ["md", "txt", "prompt"] }];

/**
 * ワークスペース内のファイルパス入力。配下で選んだファイルは相対パスへ変換する。
 * `confined` なら配下外の選択を拒否し、そうでなければ絶対パスのまま受け付ける。
 */
function FileInput({
  label,
  value,
  onChange,
  root,
  confined,
  wide,
}: {
  label: string;
  value: string | undefined;
  onChange: (value: string) => void;
  root: string | undefined;
  confined?: boolean;
  wide?: boolean;
}) {
  return (
    <PathPickerInput
      label={label}
      labelClassName="hs-label"
      fieldClassName="hs-field"
      wide={wide}
      mode="file"
      value={value ?? ""}
      onChange={onChange}
      defaultPath={root}
      relativeToRoot={root}
      requireWithinRoot={confined}
      filters={confined ? PROMPT_FILTERS : undefined}
    />
  );
}

function NumberInput({
  label,
  value,
  onChange,
  step,
  integer = true,
}: {
  label: string;
  value: number | undefined;
  onChange: (value: number | undefined) => void;
  step?: number;
  /** `false` のときだけ小数を受け付ける。 */
  integer?: boolean;
}) {
  return (
    <Field label={label}>
      <input
        className="mono"
        type="number"
        min={0}
        step={step}
        value={value !== undefined && Number.isFinite(value) ? value : ""}
        onChange={(e) => {
          const raw = e.target.value;
          // 入力途中の不正値はブラウザが空文字として渡すため、空欄化と区別する。
          if (raw === "") {
            if (!e.target.validity.badInput) onChange(undefined);
            return;
          }
          const parsed = Number(raw);
          if (!Number.isFinite(parsed) || parsed < 0 || (integer && !Number.isInteger(parsed))) return;
          onChange(parsed);
        }}
      />
    </Field>
  );
}

function Checkbox({ label, checked, onChange }: { label: string; checked: boolean; onChange: (checked: boolean) => void }) {
  return (
    <label className="hs-check">
      <input type="checkbox" checked={checked} onChange={(e) => onChange(e.target.checked)} />
      {label}
    </label>
  );
}

function Select<T extends string>({
  label,
  value,
  options,
  onChange,
}: {
  label: string;
  value: T;
  options: readonly (readonly [T, string])[];
  onChange: (value: T) => void;
}) {
  return (
    <Field label={label}>
      <select value={value} onChange={(e) => onChange(e.target.value as T)}>
        {options.map(([id, text]) => (
          <option key={id} value={id}>
            {text}
          </option>
        ))}
      </select>
    </Field>
  );
}

function TextArea({
  label,
  value,
  onChange,
  rows = 4,
  mono,
}: {
  label: string;
  value: string | undefined;
  onChange: (value: string) => void;
  rows?: number;
  mono?: boolean;
}) {
  return (
    <Field label={label} wide>
      <textarea className={mono ? "mono" : undefined} rows={rows} value={value ?? ""} onChange={(e) => onChange(e.target.value)} />
    </Field>
  );
}

/**
 * 行単位で編集する値。入力途中の空行や末尾の改行を失わないよう文字列を手元に持ち、
 * 外部から値が変わったときだけ整形し直す。
 */
function ParsedTextArea<T>({
  label,
  hint,
  value,
  format,
  parse,
  onChange,
}: {
  label: string;
  hint?: string;
  value: T;
  format: (value: T) => string;
  parse: (text: string) => T;
  onChange: (value: T) => void;
}) {
  const formatted = format(value);
  const [text, setText] = useState(formatted);
  useEffect(() => {
    setText((prev) => (format(parse(prev)) === formatted ? prev : formatted));
  }, [formatted]);
  return (
    <Field label={label} hint={hint} wide>
      <textarea
        className="mono"
        rows={Math.min(8, Math.max(2, text.split("\n").length))}
        value={text}
        onChange={(e) => {
          setText(e.target.value);
          onChange(parse(e.target.value));
        }}
      />
    </Field>
  );
}

const formatLines = (value: string[]) => value.join("\n");
const parseLines = (text: string) =>
  text
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean);
const formatPairs = (value: Record<string, string>) =>
  Object.entries(value)
    .map(([key, v]) => `${key}=${v}`)
    .join("\n");
const parsePairs = (text: string): Record<string, string> =>
  Object.fromEntries(
    parseLines(text).flatMap((line) => {
      const index = line.indexOf("=");
      const key = (index < 0 ? line : line.slice(0, index)).trim();
      return key ? [[key, index < 0 ? "" : line.slice(index + 1).trim()]] : [];
    }),
  );

function LinesInput({ label, hint, value, onChange }: { label: string; hint?: string; value: string[]; onChange: (v: string[]) => void }) {
  return <ParsedTextArea label={label} hint={hint} value={value} format={formatLines} parse={parseLines} onChange={onChange} />;
}

function PairsInput({
  label,
  value,
  onChange,
}: {
  label: string;
  value: Record<string, string>;
  onChange: (v: Record<string, string>) => void;
}) {
  const { t } = useTranslation();
  return (
    <ParsedTextArea
      label={label}
      hint={t("harness.form.pairsHint")}
      value={value}
      format={formatPairs}
      parse={parsePairs}
      onChange={onChange}
    />
  );
}

function ToolChecks({ value, onChange }: { value: BuiltinToolKind[]; onChange: (v: BuiltinToolKind[]) => void }) {
  return (
    <div className="hs-checks">
      {BUILTIN_TOOLS.map((tool) => (
        <label key={tool} className="hs-check mono">
          <input
            type="checkbox"
            checked={value.includes(tool)}
            onChange={(e) => onChange(e.target.checked ? BUILTIN_TOOLS.filter((x) => x === tool || value.includes(x)) : value.filter((x) => x !== tool))}
          />
          {tool}
        </label>
      ))}
    </div>
  );
}

function Group({ title, action, children }: { title: string; action?: ReactNode; children: ReactNode }) {
  return (
    <fieldset className="hs-group">
      <legend>
        <span>{title}</span>
        {action}
      </legend>
      <div className="hs-grid">{children}</div>
    </fieldset>
  );
}

function RemoveButton({ label, onClick }: { label: string; onClick: () => void }) {
  return (
    <button type="button" className="icon-button ghost" aria-label={label} title={label} onClick={onClick}>
      <Icon name="trash" />
    </button>
  );
}

/** 配列の各要素を枠で囲んで編集し、末尾に追加ボタンを置く。 */
function ListEditor<T>({
  items,
  onChange,
  create,
  addLabel,
  title,
  render,
}: {
  items: T[];
  onChange: (items: T[]) => void;
  create: () => T;
  addLabel: string;
  title: (item: T, index: number) => string;
  render: (item: T, update: (item: T) => void) => ReactNode;
}) {
  const { t } = useTranslation();
  return (
    <div className="hs-list">
      {items.map((item, index) => (
        <Group
          key={index}
          title={title(item, index)}
          action={
            <RemoveButton
              label={t("harness.form.removeItem", { name: title(item, index) })}
              onClick={() => onChange(items.filter((_, i) => i !== index))}
            />
          }
        >
          {render(item, (next) => onChange(items.map((x, i) => (i === index ? next : x))))}
        </Group>
      ))}
      <button type="button" className="button" onClick={() => onChange([...items, create()])}>
        <Icon name="plus" />
        {addLabel}
      </button>
    </div>
  );
}

/** `roles.<name>` のような名前付き設定。名前入力欄から追加し、各項目を個別に削除する。 */
function NamedEntries<T>({
  entries,
  onChange,
  create,
  addLabel,
  suggestions,
  render,
}: {
  entries: Record<string, T>;
  onChange: (entries: Record<string, T>) => void;
  create: () => T;
  addLabel: string;
  suggestions: string[];
  render: (value: T, update: (value: T) => void) => ReactNode;
}) {
  const { t } = useTranslation();
  const listId = useId();
  const [name, setName] = useState("");
  const trimmed = name.trim();
  const add = () => {
    onChange({ ...entries, [trimmed]: create() });
    setName("");
  };
  return (
    <div className="hs-list">
      {Object.entries(entries).map(([key, value]) => (
        <Group
          key={key}
          title={`roles.${key}`}
          action={
            <RemoveButton
              label={t("harness.form.removeItem", { name: key })}
              onClick={() => onChange(Object.fromEntries(Object.entries(entries).filter(([k]) => k !== key)))}
            />
          }
        >
          {render(value, (next) => onChange({ ...entries, [key]: next }))}
        </Group>
      ))}
      <div className="hs-add-row">
        <input
          className="mono"
          aria-label={t("harness.form.roleName")}
          placeholder={t("harness.form.roleName")}
          list={listId}
          value={name}
          onChange={(e) => setName(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && trimmed && !(trimmed in entries)) {
              e.preventDefault();
              add();
            }
          }}
        />
        <datalist id={listId}>
          {suggestions
            .filter((role) => !(role in entries))
            .map((role) => (
              <option key={role} value={role} />
            ))}
        </datalist>
        <button type="button" className="button" disabled={!trimmed || trimmed in entries} onClick={add}>
          <Icon name="plus" />
          {addLabel}
        </button>
      </div>
    </div>
  );
}

// --- 7 軸フォーム ------------------------------------------------------------------

interface AxisProps<T> {
  value: T;
  onChange: (value: T) => void;
}

/** ファイル参照の基準にするワークスペースのルート。 */
interface RootProps {
  workspaceRoot?: string;
}

export function PromptAxisForm({ value, onChange, roles, workspaceRoot }: AxisProps<PromptAxisConfig> & RootProps & { roles: string[] }) {
  const { t } = useTranslation();
  const set = (patch: Partial<PromptAxisConfig>) => onChange({ ...value, ...patch });
  return (
    <>
      <Group title={t("harness.prompt.base")}>
        <TextArea label={t("harness.prompt.basePrompt")} rows={6} value={value.base_prompt} onChange={(v) => set({ base_prompt: opt(v) })} />
        <FileInput
          label={t("harness.prompt.basePromptFile")}
          root={workspaceRoot}
          confined
          value={value.base_prompt_file}
          onChange={(v) => set({ base_prompt_file: opt(v) })}
        />
      </Group>
      <Group title={t("harness.prompt.rules")}>
        <Checkbox label={t("harness.prompt.autoloadAgentsMd")} checked={value.autoload_agents_md} onChange={(v) => set({ autoload_agents_md: v })} />
        <Checkbox
          label={t("harness.prompt.environmentFacts")}
          checked={value.include_environment_facts}
          onChange={(v) => set({ include_environment_facts: v })}
        />
        <LinesInput
          label={t("harness.prompt.rulesFiles")}
          hint={t("harness.form.linesHint")}
          value={value.workspace_rules_files}
          onChange={(v) => set({ workspace_rules_files: v })}
        />
        <TextArea label={t("harness.prompt.rulesText")} value={value.workspace_rules_text} onChange={(v) => set({ workspace_rules_text: opt(v) })} />
      </Group>
      <Group title={t("harness.prompt.roles")}>
        <NamedEntries<RolePromptOverride>
          entries={value.roles}
          onChange={(roles) => set({ roles })}
          create={() => ({})}
          addLabel={t("harness.form.addRole")}
          suggestions={roles}
          render={(role, update) => (
            <>
              <TextArea label={t("harness.prompt.systemReplace")} value={role.system_replace} onChange={(v) => update({ ...role, system_replace: opt(v) })} />
              <TextArea label={t("harness.prompt.systemAppend")} value={role.system_append} onChange={(v) => update({ ...role, system_append: opt(v) })} />
            </>
          )}
        />
      </Group>
    </>
  );
}

export function ContextAxisForm({ value, onChange, workspaceRoot }: AxisProps<ContextAxisConfig> & RootProps) {
  const { t } = useTranslation();
  const set = (patch: Partial<ContextAxisConfig>) => onChange({ ...value, ...patch });
  return (
    <>
      <Group title={t("harness.context.toolOutput")}>
        <NumberInput label={t("harness.context.maxBytes")} value={value.max_tool_output_bytes} onChange={(v) => set({ max_tool_output_bytes: v ?? 0 })} />
        <NumberInput label={t("harness.context.maxLines")} value={value.max_tool_output_lines} onChange={(v) => set({ max_tool_output_lines: v ?? 0 })} />
        <Checkbox label={t("harness.context.scratchOffload")} checked={value.scratch_offload_enabled} onChange={(v) => set({ scratch_offload_enabled: v })} />
      </Group>
      <Group title={t("harness.context.compaction")}>
        <NumberInput
          label={t("harness.context.threshold")}
          value={value.auto_compact_threshold_tokens}
          onChange={(v) => set({ auto_compact_threshold_tokens: v ?? 0 })}
        />
        <Select
          label={t("harness.context.strategy")}
          value={value.strategy}
          options={[
            ["sliding_window", "sliding_window"],
            ["structured_summary", "structured_summary"],
          ]}
          onChange={(strategy) => set({ strategy })}
        />
        <NumberInput label={t("harness.context.keepRecentTurns")} value={value.keep_recent_turns} onChange={(v) => set({ keep_recent_turns: v ?? 0 })} />
        <FileInput
          label={t("harness.context.summaryPromptFile")}
          root={workspaceRoot}
          confined
          value={value.summary_prompt_file}
          onChange={(v) => set({ summary_prompt_file: opt(v) })}
        />
        <TextArea label={t("harness.context.summaryPrompt")} value={value.summary_prompt} onChange={(v) => set({ summary_prompt: opt(v) })} />
        <LinesInput label={t("harness.context.pinnedFiles")} hint={t("harness.form.linesHint")} value={value.pinned_files} onChange={(v) => set({ pinned_files: v })} />
      </Group>
    </>
  );
}

function newMcpServer(index: number): McpServerConfig {
  return {
    id: `server_${index + 1}`,
    enabled: true,
    transport: { kind: "stdio", command: "", args: [], env: {} },
    startup_timeout_ms: 10_000,
    call_timeout_ms: 30_000,
  };
}

function McpServerForm({
  server,
  update,
  workspaceRoot,
}: RootProps & { server: McpServerConfig; update: (server: McpServerConfig) => void }) {
  const { t } = useTranslation();
  const { transport } = server;
  return (
    <>
      <TextInput label={t("harness.tools.serverId")} mono value={server.id} onChange={(id) => update({ ...server, id })} />
      <Select
        label={t("harness.tools.transport")}
        value={transport.kind}
        options={[
          ["stdio", "stdio"],
          ["streamable_http", "streamable_http"],
        ]}
        onChange={(kind) =>
          update({
            ...server,
            transport:
              kind === "stdio" ? { kind, command: "", args: [], env: {} } : { kind, url: "", headers: {} },
          })
        }
      />
      <Checkbox label={t("harness.tools.enabled")} checked={server.enabled} onChange={(enabled) => update({ ...server, enabled })} />
      {transport.kind === "stdio" ? (
        <>
          <FileInput
            label={t("harness.tools.command")}
            root={workspaceRoot}
            wide
            value={transport.command}
            onChange={(command) => update({ ...server, transport: { ...transport, command } })}
          />
          <LinesInput label={t("harness.tools.args")} hint={t("harness.form.linesHint")} value={transport.args} onChange={(args) => update({ ...server, transport: { ...transport, args } })} />
          <PairsInput label={t("harness.tools.env")} value={transport.env} onChange={(env) => update({ ...server, transport: { ...transport, env } })} />
        </>
      ) : (
        <>
          <TextInput label={t("harness.tools.url")} mono wide value={transport.url} onChange={(url) => update({ ...server, transport: { ...transport, url } })} />
          <PairsInput label={t("harness.tools.headers")} value={transport.headers} onChange={(headers) => update({ ...server, transport: { ...transport, headers } })} />
        </>
      )}
      <NumberInput label={t("harness.tools.startupTimeout")} value={server.startup_timeout_ms} onChange={(v) => update({ ...server, startup_timeout_ms: v ?? 0 })} />
      <NumberInput label={t("harness.tools.callTimeout")} value={server.call_timeout_ms} onChange={(v) => update({ ...server, call_timeout_ms: v ?? 0 })} />
    </>
  );
}

export function ToolsAxisForm({ value, onChange, roles, workspaceRoot }: AxisProps<ToolsAxisConfig> & RootProps & { roles: string[] }) {
  const { t } = useTranslation();
  const set = (patch: Partial<ToolsAxisConfig>) => onChange({ ...value, ...patch });
  return (
    <>
      <Group title={t("harness.tools.builtin")}>
        <ToolChecks value={value.builtin} onChange={(builtin) => set({ builtin })} />
      </Group>
      <Group title={t("harness.tools.mcpFilter")}>
        <LinesInput label="mcp_allow" hint={t("harness.tools.patternHint")} value={value.mcp_allow} onChange={(mcp_allow) => set({ mcp_allow })} />
        <LinesInput label="mcp_deny" hint={t("harness.tools.patternHint")} value={value.mcp_deny} onChange={(mcp_deny) => set({ mcp_deny })} />
      </Group>
      <Group title={t("harness.tools.servers")}>
        <ListEditor
          items={value.mcp_servers}
          onChange={(mcp_servers) => set({ mcp_servers })}
          create={() => newMcpServer(value.mcp_servers.length)}
          addLabel={t("harness.tools.addServer")}
          title={(server) => server.id || t("harness.tools.serverId")}
          render={(server, update) => <McpServerForm server={server} update={update} workspaceRoot={workspaceRoot} />}
        />
      </Group>
      <Group title={t("harness.tools.roles")}>
        <NamedEntries<RoleToolsOverride>
          entries={value.roles}
          onChange={(rolesValue) => set({ roles: rolesValue })}
          create={() => ({ mcp_deny: [] })}
          addLabel={t("harness.form.addRole")}
          suggestions={roles}
          render={(role, update) => (
            <>
              <Checkbox
                label={t("harness.tools.overrideBuiltin")}
                checked={role.builtin !== undefined}
                onChange={(checked) => update({ ...role, builtin: checked ? [...value.builtin] : undefined })}
              />
              {role.builtin && <ToolChecks value={role.builtin} onChange={(builtin) => update({ ...role, builtin })} />}
              <Checkbox
                label={t("harness.tools.overrideMcpAllow")}
                checked={role.mcp_allow !== undefined}
                onChange={(checked) => update({ ...role, mcp_allow: checked ? [...value.mcp_allow] : undefined })}
              />
              {role.mcp_allow && (
                <LinesInput
                  label="mcp_allow"
                  hint={t("harness.tools.denyAllHint")}
                  value={role.mcp_allow}
                  onChange={(mcp_allow) => update({ ...role, mcp_allow })}
                />
              )}
              <LinesInput label="mcp_deny" hint={t("harness.tools.patternHint")} value={role.mcp_deny} onChange={(mcp_deny) => update({ ...role, mcp_deny })} />
            </>
          )}
        />
      </Group>
    </>
  );
}

export function PolicyAxisForm({ value, onChange }: AxisProps<PolicyAxisConfig>) {
  const { t } = useTranslation();
  const set = (patch: Partial<PolicyAxisConfig>) => onChange({ ...value, ...patch });
  const decisions = DECISIONS.map((d) => [d, t(`harness.policy.decision.${d}`)] as const);
  const budget = value.budget;
  return (
    <>
      <Group title={t("harness.policy.defaults")}>
        <Select label={t("harness.policy.defaultDecision")} value={value.default_decision} options={decisions} onChange={(default_decision) => set({ default_decision })} />
      </Group>
      <Group title={t("harness.policy.budget")}>
        <NumberInput label="max_turns" value={budget.max_turns} onChange={(max_turns) => set({ budget: { ...budget, max_turns } })} />
        <NumberInput label="max_input_tokens" value={budget.max_input_tokens} onChange={(max_input_tokens) => set({ budget: { ...budget, max_input_tokens } })} />
        <NumberInput label="max_cost_usd" step={0.01} integer={false} value={budget.max_cost_usd} onChange={(max_cost_usd) => set({ budget: { ...budget, max_cost_usd } })} />
      </Group>
      <Group title={t("harness.policy.rules")}>
        <ListEditor<PolicyRule>
          items={value.rules}
          onChange={(rules) => set({ rules })}
          create={() => ({ tool: "", target_kind: "any", decision: "ask" })}
          addLabel={t("harness.policy.addRule")}
          title={(rule, index) => `#${index + 1} ${rule.tool || "*"} → ${rule.decision}`}
          render={(rule, update) => (
            <>
              <TextInput label={t("harness.policy.tool")} mono value={rule.tool} list="hs-builtin-tools" onChange={(tool) => update({ ...rule, tool })} />
              <Select
                label={t("harness.policy.targetKind")}
                value={rule.target_kind}
                options={TARGET_KINDS.map((k) => [k, k] as const)}
                onChange={(target_kind) => update({ ...rule, target_kind })}
              />
              <Select label={t("harness.policy.decisionLabel")} value={rule.decision} options={decisions} onChange={(decision) => update({ ...rule, decision })} />
              <TextInput label="command_regex" mono value={rule.command_regex} onChange={(v) => update({ ...rule, command_regex: opt(v) })} />
              <TextInput label="path_glob" mono value={rule.path_glob} onChange={(v) => update({ ...rule, path_glob: opt(v) })} />
              <TextInput label={t("harness.policy.reason")} wide value={rule.reason} onChange={(v) => update({ ...rule, reason: opt(v) })} />
            </>
          )}
        />
        <datalist id="hs-builtin-tools">
          {BUILTIN_TOOLS.map((tool) => (
            <option key={tool} value={tool} />
          ))}
        </datalist>
      </Group>
    </>
  );
}

const DEFAULT_HOOK: HookSpec = { executable: "", args: [], timeout_ms: 30_000, max_output_bytes: 65_536, fail_closed: true };

export function HooksAxisForm({ value, onChange, workspaceRoot }: AxisProps<HooksAxisConfig> & RootProps) {
  const { t } = useTranslation();
  return (
    <>
      <Group title={t("harness.hooks.general")}>
        <NumberInput
          label="max_stop_check_retries"
          value={value.max_stop_check_retries}
          onChange={(v) => onChange({ ...value, max_stop_check_retries: v ?? 0 })}
        />
      </Group>
      {HOOK_EVENTS.map((event) => {
        const spec = value[event];
        const update = (next: HookSpec | undefined) => onChange({ ...value, [event]: next });
        return (
          <Group
            key={event}
            title={event}
            action={<Checkbox label={t("harness.hooks.enabled")} checked={spec !== undefined} onChange={(on) => update(on ? { ...DEFAULT_HOOK } : undefined)} />}
          >
            <p className="hs-hint hs-wide">{t(`harness.hooks.events.${event}`)}</p>
            {spec && (
              <>
                <FileInput
                  label={t("harness.hooks.executable")}
                  root={workspaceRoot}
                  wide
                  value={spec.executable}
                  onChange={(executable) => update({ ...spec, executable })}
                />
                <LinesInput label={t("harness.tools.args")} hint={t("harness.form.linesHint")} value={spec.args} onChange={(args) => update({ ...spec, args })} />
                <NumberInput label="timeout_ms" value={spec.timeout_ms} onChange={(v) => update({ ...spec, timeout_ms: v ?? 0 })} />
                <NumberInput label="max_output_bytes" value={spec.max_output_bytes} onChange={(v) => update({ ...spec, max_output_bytes: v ?? 0 })} />
                <Checkbox label={t("harness.hooks.failClosed")} checked={spec.fail_closed} onChange={(fail_closed) => update({ ...spec, fail_closed })} />
              </>
            )}
          </Group>
        );
      })}
    </>
  );
}

function RouteFields({
  route,
  update,
  providers,
}: {
  route: ModelRouteSpec;
  update: (route: ModelRouteSpec) => void;
  providers: ProviderPresetDescriptor[];
}) {
  const { t } = useTranslation();
  const modelListId = useId();
  const providerIds = providers.map((p) => p.provider_id);
  const models = providers.find((p) => p.provider_id === route.provider_id)?.models ?? [];
  return (
    <>
      <Select
        label={t("harness.models.provider")}
        value={route.provider_id}
        options={[
          ...(providerIds.includes(route.provider_id) ? [] : [[route.provider_id, route.provider_id || "—"] as const]),
          ...providers.map((p) => [p.provider_id, p.display_name] as const),
        ]}
        onChange={(provider_id) => update({ ...route, provider_id })}
      />
      <TextInput label={t("harness.models.model")} mono list={modelListId} value={route.model_id} onChange={(model_id) => update({ ...route, model_id })} />
      <datalist id={modelListId}>
        {models.map((m) => (
          <option key={m.model_id} value={m.model_id}>
            {m.display_name}
          </option>
        ))}
      </datalist>
      <Select
        label="reasoning_effort"
        value={route.reasoning_effort ?? ""}
        options={[["", t("harness.form.inherit")] as const, ...EFFORTS.map((e) => [e, e] as const)]}
        onChange={(v) => update({ ...route, reasoning_effort: v === "" ? undefined : v })}
      />
      <TextInput label="endpoint" mono value={route.endpoint} onChange={(v) => update({ ...route, endpoint: opt(v) })} />
      <NumberInput label="temperature" step={0.1} integer={false} value={route.temperature} onChange={(temperature) => update({ ...route, temperature })} />
      <NumberInput label="max_output_tokens" value={route.max_output_tokens} onChange={(max_output_tokens) => update({ ...route, max_output_tokens })} />
    </>
  );
}

export function ModelsAxisForm({
  value,
  onChange,
  providers,
  roles,
}: AxisProps<ModelsAxisConfig> & { providers: ProviderPresetDescriptor[]; roles: string[] }) {
  const { t } = useTranslation();
  const emptyRoute = (): ModelRouteSpec => ({ ...value.primary });
  return (
    <>
      <Group title="primary">
        <RouteFields route={value.primary} update={(primary) => onChange({ ...value, primary })} providers={providers} />
      </Group>
      <Group
        title="compactor"
        action={
          <Checkbox
            label={t("harness.models.useCompactor")}
            checked={value.compactor !== undefined}
            onChange={(on) => onChange({ ...value, compactor: on ? emptyRoute() : undefined })}
          />
        }
      >
        {value.compactor ? (
          <RouteFields route={value.compactor} update={(compactor) => onChange({ ...value, compactor })} providers={providers} />
        ) : (
          <p className="hs-hint hs-wide">{t("harness.models.compactorInherit")}</p>
        )}
      </Group>
      <Group title={t("harness.models.roles")}>
        <NamedEntries<ModelRouteSpec>
          entries={value.roles}
          onChange={(rolesValue) => onChange({ ...value, roles: rolesValue })}
          create={emptyRoute}
          addLabel={t("harness.form.addRole")}
          suggestions={roles}
          render={(route, update) => <RouteFields route={route} update={update} providers={providers} />}
        />
      </Group>
    </>
  );
}

function newStage(index: number): WorkflowStageSpec {
  return {
    id: `stage_${index + 1}`,
    display_name: "",
    kind: "agent",
    depends_on: [],
    worktree: { mode: "shared" },
  };
}

function StageForm({
  stage,
  update,
  others,
  drivers,
  harnesses,
  roles,
}: {
  stage: WorkflowStageSpec;
  update: (stage: WorkflowStageSpec) => void;
  others: string[];
  drivers: string[];
  harnesses: string[];
  roles: string[];
}) {
  const { t } = useTranslation();
  const ids = useId();
  const isAgent = stage.kind === "agent";
  return (
    <>
      <TextInput label={t("harness.workflow.stageId")} mono value={stage.id} onChange={(id) => update({ ...stage, id })} />
      <TextInput label={t("harness.workflow.displayName")} value={stage.display_name} onChange={(display_name) => update({ ...stage, display_name })} />
      <Select
        label={t("harness.workflow.kind")}
        value={stage.kind}
        options={[
          ["agent", "agent"],
          ["human_gate", "human_gate"],
        ]}
        onChange={(kind) =>
          update(
            kind === "human_gate"
              ? {
                  ...stage,
                  kind,
                  driver_id: undefined,
                  harness_name: undefined,
                  role: undefined,
                  prompt_template: undefined,
                  worktree: { mode: "shared" },
                }
              : { ...stage, kind, gate_prompt: undefined },
          )
        }
      />
      {isAgent && (
        <>
          <TextInput label={t("harness.workflow.driver")} mono list={`${ids}-drivers`} value={stage.driver_id} onChange={(v) => update({ ...stage, driver_id: opt(v) })} />
          <TextInput label={t("harness.workflow.harness")} mono list={`${ids}-harnesses`} value={stage.harness_name} onChange={(v) => update({ ...stage, harness_name: opt(v) })} />
          <TextInput label={t("harness.workflow.role")} mono list={`${ids}-roles`} value={stage.role} onChange={(v) => update({ ...stage, role: opt(v) })} />
          <datalist id={`${ids}-drivers`}>
            {drivers.map((d) => (
              <option key={d} value={d} />
            ))}
          </datalist>
          <datalist id={`${ids}-harnesses`}>
            {harnesses.map((h) => (
              <option key={h} value={h} />
            ))}
          </datalist>
          <datalist id={`${ids}-roles`}>
            {roles.map((r) => (
              <option key={r} value={r} />
            ))}
          </datalist>
          <Select
            label={t("harness.workflow.worktree")}
            value={stage.worktree.mode}
            options={[
              ["shared", t("harness.workflow.worktreeShared")],
              ["isolated", t("harness.workflow.worktreeIsolated")],
            ]}
            onChange={(mode) => update({ ...stage, worktree: mode === "shared" ? { mode } : { mode, branch_prefix: "wf" } })}
          />
          {stage.worktree.mode === "isolated" && (
            <TextInput
              label="branch_prefix"
              mono
              value={stage.worktree.branch_prefix}
              onChange={(v) => update({ ...stage, worktree: { mode: "isolated", branch_prefix: opt(v) } })}
            />
          )}
        </>
      )}
      <div className="hs-field" data-wide="true" role="group" aria-label={t("harness.workflow.dependsOn")}>
        <span className="hs-label">{t("harness.workflow.dependsOn")}</span>
        {others.length === 0 ? (
          <span className="hs-hint">{t("harness.workflow.noOtherStages")}</span>
        ) : (
          <div className="hs-checks">
            {others.map((id) => (
              <label key={id} className="hs-check mono">
                <input
                  type="checkbox"
                  checked={stage.depends_on.includes(id)}
                  onChange={(e) =>
                    update({
                      ...stage,
                      depends_on: e.target.checked ? [...stage.depends_on, id] : stage.depends_on.filter((d) => d !== id),
                    })
                  }
                />
                {id}
              </label>
            ))}
          </div>
        )}
      </div>
      {isAgent ? (
        <ParsedTextArea
          label={t("harness.workflow.promptTemplate")}
          hint={t("harness.workflow.templateHint", { goal: "{{workflow_goal}}", output: "{{stages.<id>.output}}" })}
          value={stage.prompt_template ?? ""}
          format={(v) => v}
          parse={(v) => v}
          onChange={(v) => update({ ...stage, prompt_template: opt(v) })}
        />
      ) : (
        <TextArea label={t("harness.workflow.gatePrompt")} value={stage.gate_prompt} onChange={(v) => update({ ...stage, gate_prompt: opt(v) })} />
      )}
    </>
  );
}

export function WorkflowAxisForm({
  value,
  onChange,
  drivers,
  harnesses,
  roles,
}: {
  value: WorkflowAxisConfig | undefined;
  onChange: (value: WorkflowAxisConfig | undefined) => void;
  drivers: string[];
  harnesses: string[];
  roles: string[];
}) {
  const { t } = useTranslation();
  return (
    <>
      <Group
        title={t("harness.workflow.definition")}
        action={
          <Checkbox
            label={t("harness.workflow.enabled")}
            checked={value !== undefined}
            onChange={(on) => onChange(on ? { id: "workflow", display_name: "", fail_fast: true, stages: [] } : undefined)}
          />
        }
      >
        {value ? (
          <>
            <TextInput label={t("harness.workflow.id")} mono value={value.id} onChange={(id) => onChange({ ...value, id })} />
            <TextInput label={t("harness.workflow.displayName")} value={value.display_name} onChange={(display_name) => onChange({ ...value, display_name })} />
            <Checkbox label="fail_fast" checked={value.fail_fast} onChange={(fail_fast) => onChange({ ...value, fail_fast })} />
          </>
        ) : (
          <p className="hs-hint hs-wide">{t("harness.workflow.disabledHint")}</p>
        )}
      </Group>
      {value && (
        <Group title={t("harness.workflow.stages")}>
          <ListEditor
            items={value.stages}
            onChange={(stages) => onChange({ ...value, stages })}
            create={() => newStage(value.stages.length)}
            addLabel={t("harness.workflow.addStage")}
            title={(stage) => `${stage.id} · ${stage.kind}`}
            render={(stage, update) => (
              <StageForm
                stage={stage}
                update={update}
                others={value.stages.map((s) => s.id).filter((id) => id && id !== stage.id)}
                drivers={drivers}
                harnesses={harnesses}
                roles={roles}
              />
            )}
          />
        </Group>
      )}
    </>
  );
}
