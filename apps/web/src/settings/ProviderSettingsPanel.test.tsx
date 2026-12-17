import type { ProviderConnectionView } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import "../i18n";
import ProviderSettingsPanel from "./ProviderSettingsPanel";

const TEST_SECRET = "test-secret-value";

function view(overrides: Partial<ProviderConnectionView> & Pick<ProviderConnectionView, "provider_id">): ProviderConnectionView {
  return {
    driver_id: overrides.provider_id,
    kind: "plan_cli",
    auth_layer: "plan_cli",
    default_display_name: overrides.provider_id,
    display_name: overrides.provider_id,
    enabled: true,
    usable: true,
    installed: true,
    update_supported: false,
    usage_access_enabled: false,
    has_api_key: false,
    auth_status: { status: "authenticated" },
    available_models: [],
    checked_at_ms: 1,
    ...overrides,
  };
}

const codex = view({
  provider_id: "acp:codex",
  default_display_name: "Codex (ACP)",
  display_name: "Codex (ACP)",
  detected_version: "v0.174.0",
  default_command: "codex-acp",
  home_dir_env_name: "CODEX_HOME",
  default_home_dir: "~/.codex",
  auth_status: { status: "authenticated", plan_label: "ChatGPT Plus" },
  available_models: [
    {
      model_id: "gpt-5.4",
      display_name: "GPT-5.4",
      provider_id: "acp:codex",
      driver_id: "acp:codex",
      supports_reasoning: true,
      is_default: true,
      source: "driver_catalog",
    },
  ],
});

const claude = view({
  provider_id: "claude-cli",
  default_display_name: "Claude Code",
  display_name: "Claude Code",
  usable: false,
  auth_status: { status: "unauthenticated", hint: "Claude Code にログインしていません。" },
  login_command_hint: "claude login",
});

const openai = view({
  provider_id: "openai",
  driver_id: "nexum-harness",
  kind: "api_key",
  auth_layer: "api_key_or_iam",
  default_display_name: "OpenAI",
  display_name: "OpenAI",
  usable: false,
  default_endpoint: "https://api.openai.com/v1",
  auth_status: { status: "unauthenticated", hint: "API キーが未設定です。" },
});

const ollama = view({
  provider_id: "ollama",
  driver_id: "nexum-harness",
  kind: "local",
  auth_layer: "api_key_or_iam",
  default_display_name: "Ollama",
  display_name: "Ollama",
  installed: false,
  usable: false,
  auth_status: { status: "not_installed", expected_command: "ollama" },
});

type Handler = (params: never) => unknown;

function renderPanel(handlers: Record<string, Handler> = {}, providers = [codex, claude, openai, ollama]) {
  const calls: { method: string; params: unknown }[] = [];
  const callRpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    const handler = handlers[method];
    if (handler) return handler(params as never);
    if (method === "provider.connections.list" || method === "provider.connections.refresh") {
      return { providers, checked_at_ms: Date.now() };
    }
    throw new Error(`unexpected rpc ${method}`);
  }) as RpcCaller;
  const store = new CoreStore(callRpc);
  render(
    <CoreProvider value={{ store, connection: { callRpc } as DaemonConnection }}>
      <ProviderSettingsPanel />
    </CoreProvider>,
  );
  const callsOf = (method: string) => calls.filter((c) => c.method === method).map((c) => c.params);
  return { store, calls, callsOf };
}

const row = (name: string) => screen.getByRole("button", { name: new RegExp(name) }).closest("li")!;
const detail = () => document.querySelector<HTMLElement>(".nx-prov-detail")!;

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("ProviderSettingsPanel", () => {
  it("CLI と内蔵ハーネスを分けて一覧し、バージョン・認証状態・確認時刻を表示する", async () => {
    const { callsOf } = renderPanel();
    await screen.findByText("エージェント CLI（定額プラン・ローカル CLI）");
    expect(document.querySelector("[data-provider-settings-root]")).not.toBeNull();
    expect(callsOf("provider.connections.list")).toHaveLength(1);
    expect(screen.getByText("確認: たった今")).toBeTruthy();

    const [cli, builtin] = document.querySelectorAll<HTMLElement>(".nx-prov-group");
    expect(within(cli).getAllByRole("listitem").map((li) => li.querySelector(".nx-prov-row-name")?.firstChild?.textContent)).toEqual([
      "Codex (ACP)",
      "Claude Code",
    ]);
    expect(within(builtin).getAllByRole("listitem")).toHaveLength(2);
    expect(within(row("Codex")).getByText("v0.174.0")).toBeTruthy();
    expect(within(row("Codex")).getByText("認証済み · ChatGPT Plus")).toBeTruthy();
    expect(within(row("Claude Code")).getByText("未認証")).toBeTruthy();
    expect(within(row("Ollama")).getByText("未インストール")).toBeTruthy();
    expect(row("Codex").querySelector('[data-model-brand="openai"]')).not.toBeNull();
    expect(row("Claude Code").querySelector('[data-model-brand="anthropic"]')).not.toBeNull();
  });

  it("トグルはプロバイダー単位で二重送信を防ぎ、行の選択を変えない", async () => {
    let release!: () => void;
    const { callsOf } = renderPanel({
      "provider.connections.update": (params: { provider_id: string; enabled: boolean }) =>
        new Promise((resolve) => (release = () => resolve({ ...claude, enabled: params.enabled, auth_status: { status: "disabled" } }))),
    });
    await screen.findByText("Claude Code");
    const toggle = within(row("Claude Code")).getByRole("switch", { name: "Claude Code を有効にする" });
    expect(toggle.getAttribute("aria-checked")).toBe("true");
    fireEvent.click(toggle);
    fireEvent.click(toggle);
    expect(callsOf("provider.connections.update")).toEqual([{ provider_id: "claude-cli", enabled: false }]);
    expect((toggle as HTMLButtonElement).disabled).toBe(true);
    expect(detail().getAttribute("data-provider-id")).toBe("acp:codex");
    await act(async () => release());
    await waitFor(() => expect(within(row("Claude Code")).getByRole("switch").getAttribute("aria-checked")).toBe("false"));
    expect(within(row("Claude Code")).getByText("無効")).toBeTruthy();
  });

  it("CLI の表示名・バイナリパス・CODEX_HOME・使用状況アクセスを保存し、clear_* は単独で送る", async () => {
    const { callsOf } = renderPanel({
      "provider.connections.update": (params: Record<string, unknown>) => ({
        ...codex,
        binary_path_override: typeof params.binary_path === "string" ? params.binary_path : codex.binary_path_override,
        usage_access_enabled: params.usage_access_enabled ?? codex.usage_access_enabled,
      }),
    });
    await screen.findByText("ランタイム");
    const pane = detail();

    fireEvent.change(within(pane).getByLabelText("表示名"), { target: { value: "My Codex" } });
    fireEvent.click(within(within(pane).getByLabelText("表示名").closest("form")!).getByRole("button", { name: "保存" }));
    await waitFor(() => expect(callsOf("provider.connections.update")).toHaveLength(1));

    const binary = within(pane).getByLabelText("バイナリのパス") as HTMLInputElement;
    expect(binary.placeholder).toBe("codex-acp");
    fireEvent.change(binary, { target: { value: "  /opt/codex-acp  " } });
    fireEvent.submit(binary.closest("form")!);
    await waitFor(() => expect(binary.value).toBe("/opt/codex-acp"));
    fireEvent.change(binary, { target: { value: "" } });
    fireEvent.submit(binary.closest("form")!);
    await waitFor(() => expect(callsOf("provider.connections.update")).toHaveLength(3));

    const home = within(pane).getByLabelText("CODEX_HOME のパス") as HTMLInputElement;
    expect(home.placeholder).toBe("~/.codex");
    fireEvent.change(home, { target: { value: "/data/codex" } });
    fireEvent.submit(home.closest("form")!);
    await waitFor(() => expect(callsOf("provider.connections.update")).toHaveLength(4));

    fireEvent.click(within(pane).getByRole("switch", { name: "使用状況へのアクセス" }));
    expect(within(pane).getByText("セッション履歴を読み取ります。")).toBeTruthy();

    await waitFor(() => expect(callsOf("provider.connections.update")).toHaveLength(5));
    expect(callsOf("provider.connections.update")).toEqual([
      { provider_id: "acp:codex", display_name: "My Codex" },
      { provider_id: "acp:codex", binary_path: "/opt/codex-acp" },
      { provider_id: "acp:codex", clear_binary_path: true },
      { provider_id: "acp:codex", home_dir: "/data/codex" },
      { provider_id: "acp:codex", usage_access_enabled: true },
    ]);
    for (const params of callsOf("provider.connections.update") as Record<string, unknown>[]) {
      expect(params.clear_binary_path && "binary_path" in params).toBeFalsy();
    }
  });

  it("未認証 CLI はログインコマンドのヒントとコピーを出し、今すぐ確認で接続テストする", async () => {
    const writeText = vi.fn(async () => {});
    Object.assign(navigator, { clipboard: { writeText } });
    const { callsOf } = renderPanel({
      "provider.connections.test": () => ({ provider: { ...claude, usable: true, auth_status: { status: "authenticated" } }, ok: true, message: "接続できました。" }),
    });
    fireEvent.click(await screen.findByRole("button", { name: /Claude Code/ }));
    const pane = detail();
    expect(pane.getAttribute("data-provider-id")).toBe("claude-cli");
    expect(within(pane).getByText("Claude Code にログインしていません。")).toBeTruthy();
    expect(within(pane).getByText("claude login")).toBeTruthy();
    expect(within(pane).getByText("有効化・認証後に利用可能なモデルが表示されます")).toBeTruthy();
    fireEvent.click(within(pane).getByRole("button", { name: "コマンドをコピー" }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith("claude login"));

    fireEvent.click(within(pane).getByRole("button", { name: "今すぐ確認" }));
    expect(await within(detail()).findByText("接続できました。")).toBeTruthy();
    expect(callsOf("provider.connections.test")).toEqual([{ provider_id: "claude-cli" }]);
    expect(within(row("Claude Code")).getByText("認証済み")).toBeTruthy();
  });

  it("API キーは OS キーリングへ保存・削除し、送信後は入力欄に平文を残さない", async () => {
    const { callsOf, store } = renderPanel({
      "secret.set_provider_key": () => ({ status: { provider_id: "openai", display_name: "OpenAI", auth_scheme: "keyring_api_key", configured: true } }),
      "secret.delete_provider_key": () => ({ status: { provider_id: "openai", display_name: "OpenAI", auth_scheme: "keyring_api_key", configured: false } }),
    });
    fireEvent.click(await screen.findByRole("button", { name: /OpenAI/ }));
    const pane = detail();
    expect(within(pane).getByText("未設定")).toBeTruthy();
    expect((within(pane).getByLabelText("エンドポイント URL") as HTMLInputElement).placeholder).toBe("https://api.openai.com/v1");
    const input = within(pane).getByLabelText("新しい API キー") as HTMLInputElement;
    expect(input.type).toBe("password");
    expect(input.autocomplete).toBe("off");
    fireEvent.change(input, { target: { value: TEST_SECRET } });
    fireEvent.click(within(pane).getByRole("button", { name: "キーを保存" }));
    await waitFor(() => expect(callsOf("secret.set_provider_key")).toEqual([{ provider_id: "openai", api_key: TEST_SECRET }]));
    await waitFor(() => expect(input.value).toBe(""));
    expect(document.body.innerHTML).not.toContain(TEST_SECRET);
    expect(JSON.stringify(store.getState())).not.toContain(TEST_SECRET);
  });

  it("キー設定済みのプロバイダーは削除ボタンを出し、エンドポイントの既定に戻すは clear のみ送る", async () => {
    const configured: ProviderConnectionView = {
      ...openai,
      has_api_key: true,
      usable: true,
      auth_status: { status: "authenticated" },
      endpoint_override: "https://proxy.example.invalid/v1",
    };
    const { callsOf } = renderPanel(
      {
        "secret.delete_provider_key": () => ({ status: { provider_id: "openai", display_name: "OpenAI", auth_scheme: "keyring_api_key", configured: false } }),
        "provider.connections.update": () => ({ ...configured, endpoint_override: undefined }),
      },
      [configured],
    );
    await screen.findByText("OS キーリングに設定済み");
    expect(within(row("OpenAI")).getByText("認証済み · API キー（OS キーリング）")).toBeTruthy();
    fireEvent.click(within(detail()).getByRole("button", { name: "削除" }));
    await waitFor(() => expect(callsOf("secret.delete_provider_key")).toEqual([{ provider_id: "openai" }]));
    const endpoint = within(detail()).getByLabelText("エンドポイント URL").closest("form")!;
    fireEvent.click(within(endpoint).getByRole("button", { name: "既定に戻す" }));
    await waitFor(() => expect(callsOf("provider.connections.update")).toEqual([{ provider_id: "openai", clear_endpoint_override: true }]));
  });

  it("API キーの保存・削除は provider_connections_changed を待たずに状態表示へ反映する", async () => {
    let hasKey = false;
    const current = () =>
      hasKey ? { ...openai, has_api_key: true, usable: true, auth_status: { status: "authenticated" as const } } : openai;
    renderPanel({
      "provider.connections.list": () => ({ providers: [current()], checked_at_ms: Date.now() }),
      "secret.set_provider_key": () => {
        hasKey = true;
        return { status: { provider_id: "openai", display_name: "OpenAI", auth_scheme: "keyring_api_key", configured: true } };
      },
      "secret.delete_provider_key": () => {
        hasKey = false;
        return { status: { provider_id: "openai", display_name: "OpenAI", auth_scheme: "keyring_api_key", configured: false } };
      },
    });
    await screen.findByText("API キー（OS キーリング）");
    expect(within(detail()).getByText("未設定")).toBeTruthy();
    fireEvent.change(within(detail()).getByLabelText("新しい API キー"), { target: { value: TEST_SECRET } });
    fireEvent.click(within(detail()).getByRole("button", { name: "キーを保存" }));
    expect(await within(detail()).findByText("OS キーリングに設定済み")).toBeTruthy();
    expect(within(row("OpenAI")).getByText("認証済み · API キー（OS キーリング）")).toBeTruthy();
    fireEvent.click(within(detail()).getByRole("button", { name: "削除" }));
    expect(await within(detail()).findByText("未設定")).toBeTruthy();
  });

  it("未変更のまま保存しても clear_* を送らず、パス・URL の形式ヒントを表示する", async () => {
    const { callsOf } = renderPanel();
    await screen.findByText("ランタイム");
    const binary = within(detail()).getByLabelText("バイナリのパス") as HTMLInputElement;
    fireEvent.submit(binary.closest("form")!);
    await act(async () => {});
    expect(callsOf("provider.connections.update")).toEqual([]);
    expect(within(detail()).getAllByText("絶対パス、または ~/ から始まるパス")).toHaveLength(2);
    fireEvent.click(screen.getByRole("button", { name: /OpenAI/ }));
    expect(within(detail()).getByText("http:// または https:// で始まる URL")).toBeTruthy();
  });

  it("コマンドのコピーに失敗したらエラーを表示する", async () => {
    Object.assign(navigator, { clipboard: { writeText: vi.fn(async () => Promise.reject(new Error("denied"))) } });
    renderPanel();
    fireEvent.click(await screen.findByRole("button", { name: /Claude Code/ }));
    fireEvent.click(within(detail()).getByRole("button", { name: "コマンドをコピー" }));
    expect(await within(detail()).findByRole("alert")).toBeTruthy();
  });

  it("先行読込が失敗して空のまま確定していれば、マウント時に 1 度だけ取り直す", async () => {
    let fail = true;
    const calls: string[] = [];
    const callRpc = (async (method: string) => {
      calls.push(method);
      if (method !== "provider.connections.list") throw new Error(`unexpected rpc ${method}`);
      if (fail) throw new Error("unavailable");
      return { providers: [codex], checked_at_ms: Date.now() };
    }) as RpcCaller;
    const store = new CoreStore(callRpc);
    await expect(store.loadProviderConnections()).rejects.toThrow();
    expect(store.getState()).toMatchObject({ providerConnectionsLoaded: true, providerConnections: [] });
    fail = false;
    render(
      <CoreProvider value={{ store, connection: { callRpc } as DaemonConnection }}>
        <ProviderSettingsPanel />
      </CoreProvider>,
    );
    expect(await screen.findByText("Codex (ACP)", { selector: ".nx-prov-row-name *, h3" })).toBeTruthy();
    expect(calls).toEqual(["provider.connections.list", "provider.connections.list"]);
  });

  it("すべて更新は refresh を呼び、失敗時は内部値を含まない日本語エラーを出す", async () => {
    let fail = false;
    const { callsOf } = renderPanel({
      "provider.connections.refresh": () => {
        if (fail) throw new Error("internal_error: /srv/example/auth.json");
        return { providers: [codex], checked_at_ms: Date.now() };
      },
    });
    await screen.findByText("Claude Code");
    fireEvent.click(screen.getByRole("button", { name: "すべて更新" }));
    await waitFor(() => expect(callsOf("provider.connections.refresh")).toEqual([{}]));
    await waitFor(() => expect(screen.queryByText("Claude Code")).toBeNull());
    fail = true;
    fireEvent.click(screen.getByRole("button", { name: "すべて更新" }));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).not.toContain("/srv/example");
    expect(alert.textContent).not.toBe("");
  });
});
