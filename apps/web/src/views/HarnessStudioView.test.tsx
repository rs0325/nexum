import type {
  HarnessConfig,
  HarnessInspectPromptResult,
  HarnessSaveParams,
  HarnessSummary,
  ProviderKeyStatus,
  WorkflowRunDetail,
} from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import { DaemonRpcError } from "../daemon-client/http";
import "../i18n";
import { INSPECT_DEBOUNCE_MS } from "./HarnessPromptInspector";
import HarnessStudioView from "./HarnessStudioView";

function config(overrides: Partial<HarnessConfig> = {}): HarnessConfig {
  return {
    schema_version: 1,
    name: "default",
    display_name: "Default",
    description: "",
    prompt: {
      autoload_agents_md: true,
      workspace_rules_files: [],
      include_environment_facts: true,
      roles: { architect: { system_append: "design only" } },
    },
    context: {
      max_tool_output_bytes: 32768,
      max_tool_output_lines: 400,
      scratch_offload_enabled: true,
      auto_compact_threshold_tokens: 80000,
      strategy: "structured_summary",
      keep_recent_turns: 6,
      pinned_files: ["AGENTS.md"],
    },
    tools: { builtin: ["fs_read", "fs_list"], mcp_allow: ["*"], mcp_deny: [], mcp_servers: [], roles: {} },
    policy: { default_decision: "ask", budget: { max_turns: 30 }, rules: [] },
    hooks: { max_stop_check_retries: 3 },
    models: { primary: { provider_id: "openai", model_id: "model-a" }, roles: {} },
    workflow: {
      id: "pipeline",
      display_name: "Pipeline",
      fail_fast: true,
      stages: [{ id: "design", display_name: "Design", kind: "agent", depends_on: [], worktree: { mode: "shared" } }],
    },
    ...overrides,
  };
}

const summaries: HarnessSummary[] = [
  { name: "default", display_name: "Default", description: "", scope: "builtin", has_workflow: true, roles: ["architect"] },
  { name: "custom", display_name: "Custom", description: "", scope: "workspace", has_workflow: false, roles: [] },
];

const inspectResult: HarnessInspectPromptResult = {
  combined_prompt: "BASE\n\nRULES",
  total_estimated_tokens: 1234,
  sections: [
    { kind: "base", label: "base prompt", content: "BASE", char_count: 4000, estimated_tokens: 1000 },
    {
      kind: "workspace_rules",
      label: "workspace rules",
      source_path: ".nexum/rules.md",
      content: "RULES",
      char_count: 900,
      estimated_tokens: 234,
    },
  ],
  resolved_model: { provider_id: "openai", model_id: "model-a", reasoning_effort: "medium" },
};

const keyStatus: ProviderKeyStatus = {
  provider_id: "openai",
  display_name: "OpenAI",
  auth_scheme: "keyring_api_key",
  configured: false,
};

const run: WorkflowRunDetail = {
  workflow_run_id: "r1",
  workspace_id: "w1",
  harness_name: "default",
  workflow_id: "pipeline",
  display_name: "Pipeline",
  goal_prompt: "ship it",
  status: "running",
  stages: [],
  created_at_ms: 1,
  updated_at_ms: 1,
};

type Handler = (params: unknown) => unknown;

async function setup(overrides: Record<string, Handler> = {}) {
  const calls: { method: string; params: unknown }[] = [];
  const handlers: Record<string, Handler> = {
    "workspace.list": () => ({
      workspaces: [{ workspace_id: "w1", name: "repo", root_path: "/w", is_git_repo: false, created_at_ms: 1, updated_at_ms: 1 }],
    }),
    "driver.list": () => ({ drivers: [] }),
    "session.list": () => ({ sessions: [] }),
    "pty.list": () => ({ ptys: [] }),
    "attention.list": () => ({ items: [] }),
    "workflow.list": () => ({ runs: [] }),
    "harness.list": () => ({ harnesses: summaries, providers: [] }),
    "harness.get": (params) => {
      const { name } = params as { name: string };
      const summary = summaries.find((s) => s.name === name)!;
      return { summary, config: config({ name }), raw_toml: `name = "${name}"\n` };
    },
    "harness.save": (params) => {
      const { name, source } = params as HarnessSaveParams;
      const saved = source.kind === "config" ? source.config : config({ name, display_name: "From TOML" });
      return { summary: summaries[0], config: saved, raw_toml: `# normalized\nname = "${name}"\n`, warnings: [] };
    },
    "harness.inspect_prompt": () => inspectResult,
    "secret.list_provider_keys": () => ({ providers: [keyStatus], backend_available: true }),
    "secret.set_provider_key": () => ({ status: { ...keyStatus, configured: true, updated_at_ms: 5 } }),
    "workflow.run": () => ({ run }),
    ...overrides,
  };
  const rpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    const handler = handlers[method];
    if (!handler) throw new Error(`unexpected rpc ${method}`);
    return handler(params);
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "0.4", current_seq_id: 1 } });
  const settle = (ms = 0) =>
    act(async () => {
      await new Promise((resolve) => setTimeout(resolve, ms));
    });
  await settle();
  store.setActiveView("studio");
  const view = render(
    <CoreProvider value={{ store, connection: {} as DaemonConnection }}>
      <HarnessStudioView workspaceId="w1" />
    </CoreProvider>,
  );
  await settle();
  await settle();
  const called = (method: string) => calls.filter((c) => c.method === method).map((c) => c.params);
  return { store, view, settle, called };
}

describe("HarnessStudioView", () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });


  it("ハーネス選択にスコープを表示し、組み込みは削除不可、縦タブを 2 セクションに分けて並べる", async () => {
    const { view, settle } = await setup();
    expect(view.container.querySelector('[data-harness-studio-root="true"]')).not.toBeNull();
    const picker = screen.getByRole("combobox", { name: "ハーネス" }) as HTMLSelectElement;
    expect([...picker.options].map((o) => o.textContent)).toEqual(["Default [Built-in]", "Custom [Workspace]"]);
    expect(picker.value).toBe("default");
    expect(screen.getByRole("button", { name: "削除" }).hasAttribute("disabled")).toBe(true);
    expect(screen.getByRole("button", { name: "上書き作成" }).getAttribute("title")).toBe("ワークスペースへ上書き作成");

    const settings = screen.getByRole("tablist", { name: "ハーネス設定" });
    expect(settings.getAttribute("aria-orientation")).toBe("vertical");
    expect(within(settings).getAllByRole("tab").map((tab) => tab.textContent)).toEqual([
      "Prompt",
      "Context",
      "Tools & MCP",
      "Policy & Budget",
      "Hooks (6)",
      "Models",
      "Workflow DAG",
      "TOML 編集",
    ]);
    const tools = screen.getByRole("tablist", { name: "ツール・管理" });
    expect(within(tools).getAllByRole("tab").map((tab) => tab.textContent)).toEqual([
      "Prompt Inspector",
      "プロバイダ API キー",
      "ワークフロー実行履歴",
    ]);
    // ワークフロー起動フォームは Workflow DAG タブ以外のフォームへ出さない。
    expect(screen.queryByLabelText("目標プロンプト")).toBeNull();

    fireEvent.change(picker, { target: { value: "custom" } });
    await settle();
    expect(screen.getByRole("button", { name: "削除" }).hasAttribute("disabled")).toBe(false);
    expect(screen.queryByRole("button", { name: "上書き作成" })).toBeNull();
  });

  it("縦タブで 11 ビューすべてを右ペインへ切り替えて表示する", async () => {
    const { settle } = await setup({ "workflow.list": () => ({ runs: [run] }) });
    const open = (name: string | RegExp) => {
      const tab = screen.getByRole("tab", { name });
      fireEvent.click(tab);
      expect(tab.getAttribute("aria-selected")).toBe("true");
    };
    expect((screen.getByLabelText("AGENTS.md を自動読込") as HTMLInputElement).checked).toBe(true);
    expect((screen.getByLabelText("表示名") as HTMLInputElement).value).toBe("Default");
    open("Context");
    expect((screen.getByLabelText("保持する直近ターン数") as HTMLInputElement).value).toBe("6");
    open("Tools & MCP");
    expect(screen.getByText("ネイティブツール")).toBeTruthy();
    open("Policy & Budget");
    expect(screen.getByLabelText("max_cost_usd")).toBeTruthy();
    open("Hooks (6)");
    expect(screen.getByText("on_stop_check")).toBeTruthy();
    open("Models");
    const routes = screen.getByRole("list", { name: "Models" });
    expect(within(routes).getByText("openai/model-a")).toBeTruthy();
    expect(routes.querySelector('[data-model-brand="openai"]')).not.toBeNull();
    open("Workflow DAG");
    expect((screen.getByLabelText("ワークフロー ID") as HTMLInputElement).value).toBe("pipeline");
    expect(screen.getByLabelText("目標プロンプト")).toBeTruthy();
    open("TOML 編集");
    expect((screen.getByLabelText("TOML ソース") as HTMLTextAreaElement).value).toBe('name = "default"\n');
    open("Prompt Inspector");
    await settle(INSPECT_DEBOUNCE_MS + 50);
    expect(screen.getByTestId("inspector-total").textContent).toBe((1234).toLocaleString());
    expect(document.querySelector('.hs-inspector [data-model-brand="openai"]')).not.toBeNull();
    open("プロバイダ API キー");
    expect(screen.getByLabelText("OpenAI の API キー")).toBeTruthy();
    open(/^ワークフロー実行履歴/);
    expect(within(screen.getByRole("tab", { name: /^ワークフロー実行履歴/ })).getByText("1")).toBeTruthy();
    expect(screen.getByText("Pipeline")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Pipeline を中止" })).toBeTruthy();
    expect(screen.getByLabelText("目標プロンプト")).toBeTruthy();
    // 保存・検証ヘッダはどのタブでも右ペイン上部に残る。
    expect(screen.getByRole("heading", { name: "Default" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "検証" })).toBeTruthy();
  });

  it("プロンプトファイルはワークスペース相対パスで参照し、ワークスペース外の選択は反映せず警告する", async () => {
    const invoke = vi
      .fn()
      .mockResolvedValueOnce({ canceled: false, path: "/w/.nexum/prompts/base.md" })
      .mockResolvedValueOnce({ canceled: false, path: "/etc/summary.md" });
    window.__TAURI_INTERNALS__ = { invoke } as unknown as TauriInternals;
    try {
      const { settle } = await setup();
      fireEvent.click(screen.getByRole("button", { name: "ベースプロンプトファイルを参照" }));
      await settle();
      expect(invoke).toHaveBeenLastCalledWith("desktop_pick_file", expect.objectContaining({ defaultPath: "/w" }));
      expect((screen.getByLabelText("ベースプロンプトファイル") as HTMLInputElement).value).toBe(".nexum/prompts/base.md");
      expect(screen.getByText("未保存")).toBeTruthy();

      fireEvent.click(screen.getByRole("tab", { name: "Context" }));
      fireEvent.click(screen.getByRole("button", { name: "要約プロンプトファイルを参照" }));
      await settle();
      expect((screen.getByLabelText("要約プロンプトファイル") as HTMLInputElement).value).toBe("");
      expect(screen.getByRole("alert").textContent).toContain("/w");
    } finally {
      delete window.__TAURI_INTERNALS__;
    }
  });

  it("フォーム編集を validate_only で TOML へ変換し、TOML のエラーは構造化表示して編集内容を保持する", async () => {
    const { settle, called } = await setup();
    fireEvent.click(screen.getByRole("tab", { name: "Context" }));
    fireEvent.change(screen.getByLabelText("保持する直近ターン数"), { target: { value: "9" } });
    expect(screen.getByText("未保存")).toBeTruthy();

    fireEvent.click(screen.getByRole("tab", { name: "TOML 編集" }));
    // 通信中の再送は弾く。
    fireEvent.click(screen.getByRole("button", { name: "検証" }));
    await settle();
    const saves = called("harness.save") as HarnessSaveParams[];
    expect(saves).toHaveLength(1);
    expect(saves[0]).toMatchObject({ workspace_id: "w1", name: "default", validate_only: true, source: { kind: "config" } });
    expect(saves[0].source.kind === "config" && saves[0].source.config.context.keep_recent_turns).toBe(9);
    const toml = screen.getByLabelText("TOML ソース") as HTMLTextAreaElement;
    expect(toml.value).toBe('# normalized\nname = "default"\n');

    cleanup();
    const second = await setup({
      "harness.save": (params) => {
        const { source } = params as HarnessSaveParams;
        if (source.kind === "raw_toml") {
          throw new DaemonRpcError({ code: "invalid_harness_config", message: "unknown field `bogus`", data: { line: 3 } });
        }
        return { summary: summaries[0], config: source.config, raw_toml: "x = 1\n", warnings: [] };
      },
    });
    fireEvent.click(screen.getByRole("tab", { name: "TOML 編集" }));
    const editor = screen.getByLabelText("TOML ソース") as HTMLTextAreaElement;
    fireEvent.change(editor, { target: { value: "bogus = true\n" } });
    fireEvent.click(screen.getByRole("tab", { name: "Prompt" }));
    await second.settle();
    const alert = screen.getByRole("alert");
    expect(alert.getAttribute("data-code")).toBe("invalid_harness_config");
    expect(within(alert).getByText("ハーネス設定が不正です")).toBeTruthy();
    expect(within(alert).getByText("unknown field `bogus`")).toBeTruthy();
    expect((screen.getByLabelText("TOML ソース") as HTMLTextAreaElement).value).toBe("bogus = true\n");
    expect(screen.getByRole("tab", { name: "TOML 編集" }).getAttribute("aria-selected")).toBe("true");
    expect(screen.getByRole("tab", { name: "Prompt" }).getAttribute("aria-selected")).toBe("false");
  });

  it("Prompt Inspector が編集中の設定と役割でセクション別トークンを表示する", async () => {
    const { settle, called } = await setup();
    fireEvent.click(screen.getByRole("tab", { name: "Prompt Inspector" }));
    await settle(INSPECT_DEBOUNCE_MS + 50);
    expect(screen.getByTestId("inspector-total").textContent).toBe((1234).toLocaleString());
    const sections = document.querySelectorAll(".hs-prompt-section");
    expect([...sections].map((s) => s.getAttribute("data-kind"))).toEqual(["base", "workspace_rules"]);
    expect(screen.getByText("1000 tokens · 4000 文字")).toBeTruthy();
    expect(screen.getByText(".nexum/rules.md")).toBeTruthy();

    fireEvent.change(screen.getByLabelText("役割"), { target: { value: "architect" } });
    await settle(INSPECT_DEBOUNCE_MS + 50);
    const last = called("harness.inspect_prompt").at(-1) as { role?: string; config_override: HarnessConfig };
    expect(last.role).toBe("architect");
    expect(last.config_override.name).toBe("default");
  });

  it("API キーは password 入力で送信直後に空へ戻し、キーリング不可なら警告する", async () => {
    const { settle, called } = await setup();
    fireEvent.click(screen.getByRole("tab", { name: "プロバイダ API キー" }));
    const input = screen.getByLabelText("OpenAI の API キー") as HTMLInputElement;
    expect(input.type).toBe("password");
    expect(input.getAttribute("autocomplete")).toBe("off");
    fireEvent.change(input, { target: { value: "sk-secret" } });
    fireEvent.submit(input.closest("form")!);
    expect(input.value).toBe("");
    await settle();
    expect(called("secret.set_provider_key")).toEqual([{ provider_id: "openai", api_key: "sk-secret" }]);
    expect(screen.getByText("Configured")).toBeTruthy();
    expect(document.body.innerHTML).not.toContain("sk-secret");

    cleanup();
    await setup({
      "secret.list_provider_keys": () => ({ providers: [keyStatus], backend_available: false, backend_reason: "no keyring" }),
    });
    fireEvent.click(screen.getByRole("tab", { name: "プロバイダ API キー" }));
    expect(screen.getByText("OS キーリングを利用できないため、キーを登録できません。")).toBeTruthy();
    expect((screen.getByLabelText("OpenAI の API キー") as HTMLInputElement).disabled).toBe(true);
  });

  it("harness.get の遅延応答が逆転しても最新の選択を開き、古い応答とエラーは捨てる", async () => {
    let initial = true;
    const pending: Record<string, { resolve: (v: unknown) => void; reject: (e: unknown) => void }> = {};
    const { settle } = await setup({
      "harness.get": (params) => {
        const { name } = params as { name: string };
        const summary = summaries.find((s) => s.name === name)!;
        const result = { summary, config: config({ name, display_name: summary.display_name }), raw_toml: "" };
        if (initial) {
          initial = false;
          return result;
        }
        return new Promise((resolve, reject) => {
          pending[name] = { resolve: () => resolve(result), reject };
        });
      },
    });
    const picker = screen.getByRole("combobox", { name: "ハーネス" }) as HTMLSelectElement;
    expect(screen.getByRole("heading", { name: "Default" })).toBeTruthy();
    fireEvent.change(picker, { target: { value: "custom" } });
    // 読込中でも選択は選び直せる。
    expect(picker.disabled).toBe(false);
    fireEvent.change(picker, { target: { value: "default" } });
    pending.default.resolve(null);
    await settle();
    pending.custom.reject(new Error("stale failure"));
    await settle();
    expect(screen.getByRole("heading", { name: "Default" })).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(picker.value).toBe("default");

    fireEvent.change(picker, { target: { value: "custom" } });
    fireEvent.change(picker, { target: { value: "default" } });
    pending.default.resolve(null);
    await settle();
    pending.custom.resolve(null);
    await settle();
    expect(screen.getByRole("heading", { name: "Default" })).toBeTruthy();
  });

  it("役割別 mcp_allow は未上書き（継承）と空配列（全 MCP 拒否）を区別して送る", async () => {
    const { settle, called } = await setup({
      "harness.get": () => ({
        summary: summaries[0],
        config: config({ tools: { builtin: ["fs_read"], mcp_allow: ["*"], mcp_deny: [], mcp_servers: [], roles: { reviewer: { mcp_deny: [] } } } }),
        raw_toml: "",
      }),
    });
    const allowInputs = () => screen.getAllByLabelText(/^mcp_allow/).filter((el) => el.tagName === "TEXTAREA");
    const lastRole = () => {
      const saves = called("harness.save") as HarnessSaveParams[];
      const source = saves.at(-1)!.source;
      return source.kind === "config" ? source.config.tools.roles.reviewer : null;
    };
    fireEvent.click(screen.getByRole("tab", { name: "Tools & MCP" }));
    expect(allowInputs()).toHaveLength(1);
    fireEvent.click(screen.getByLabelText("mcp_allow を上書き"));
    const roleAllow = allowInputs()[1] as HTMLTextAreaElement;
    expect(roleAllow.value).toBe("*");
    fireEvent.change(roleAllow, { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "検証" }));
    await settle();
    expect(lastRole()?.mcp_allow).toEqual([]);

    fireEvent.click(screen.getByLabelText("mcp_allow を上書き"));
    fireEvent.click(screen.getByRole("button", { name: "検証" }));
    await settle();
    expect(lastRole()?.mcp_allow).toBeUndefined();
    expect(allowInputs()).toHaveLength(1);
  });

  it("数値入力は負数・整数欄の小数・非有限値を受け付けず、小数を許す欄だけ小数を反映する", async () => {
    await setup();
    fireEvent.click(screen.getByRole("tab", { name: "Context" }));
    const turns = screen.getByLabelText("保持する直近ターン数") as HTMLInputElement;
    for (const value of ["-1", "1.5"]) {
      fireEvent.change(turns, { target: { value } });
      expect(turns.value).toBe("6");
    }
    // 数値として解釈できない入力は、ブラウザが badInput 付きの空文字として渡す。
    Object.defineProperty(turns, "validity", { configurable: true, value: { badInput: true } });
    fireEvent.change(turns, { target: { value: "" } });
    expect(turns.value).toBe("6");
    delete (turns as { validity?: unknown }).validity;
    expect(screen.queryByText("未保存")).toBeNull();

    fireEvent.click(screen.getByRole("tab", { name: "Policy & Budget" }));
    const cost = screen.getByLabelText("max_cost_usd") as HTMLInputElement;
    fireEvent.change(cost, { target: { value: "-0.5" } });
    expect(screen.queryByText("未保存")).toBeNull();
    fireEvent.change(cost, { target: { value: "0.5" } });
    expect(cost.value).toBe("0.5");
    expect(screen.getByText("未保存")).toBeTruthy();
  });

  it("ワークスペース定義を削除して選択が外れたら Prompt Inspector の結果を消す", async () => {
    let listed = summaries;
    const { settle } = await setup({
      "harness.list": () => ({ harnesses: listed, providers: [] }),
      "harness.delete": () => {
        listed = [summaries[0]];
        return { deleted: true };
      },
    });
    vi.spyOn(window, "confirm").mockReturnValue(true);
    fireEvent.change(screen.getByRole("combobox", { name: "ハーネス" }), { target: { value: "custom" } });
    await settle();
    fireEvent.click(screen.getByRole("tab", { name: "Prompt Inspector" }));
    await settle(INSPECT_DEBOUNCE_MS + 50);
    expect(screen.getByTestId("inspector-total")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "削除" }));
    await settle();
    await settle();
    expect(screen.queryByTestId("inspector-total")).toBeNull();
    expect(screen.getByText("ハーネスを選ぶと組み立て後のプロンプトを表示します。")).toBeTruthy();
  });

  it("workflow.run の成功後に Canvas ビューへ遷移する", async () => {
    const { store, settle, called } = await setup();
    fireEvent.click(screen.getByRole("tab", { name: "Workflow DAG" }));
    fireEvent.change(screen.getByLabelText("目標プロンプト"), { target: { value: "ship it" } });
    fireEvent.click(screen.getByRole("button", { name: "ワークフロー実行" }));
    await settle();
    expect(called("workflow.run")).toEqual([{ workspace_id: "w1", harness_name: "default", goal_prompt: "ship it" }]);
    expect(store.getState().activeView).toBe("canvas");
    expect(store.getState().workflowRunsByWorkspace.w1.map((r) => r.workflow_run_id)).toEqual(["r1"]);
  });
});
