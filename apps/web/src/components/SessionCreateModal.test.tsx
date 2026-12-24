import type {
  DriverDescriptor,
  PermissionMode,
  ProviderConnectionView,
  SessionSummary,
  WorkspaceRecord,
  WsServerEnvelope,
} from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import type { ComponentProps } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller, RpcMethod } from "../daemon-client";
import "../i18n";
import SessionCreateModal from "./SessionCreateModal";

const ws = (id: string, name: string, extra: Partial<WorkspaceRecord> = {}): WorkspaceRecord => ({
  workspace_id: id,
  name,
  root_path: `/work/${name}`,
  is_git_repo: true,
  sort_order: 0,
  is_collapsed: false,
  created_at_ms: 1,
  updated_at_ms: 1,
  ...extra,
});

const created = (workspaceId: string): SessionSummary => ({
  session_id: "s-new",
  workspace_id: workspaceId,
  driver_id: "claude-code",
  title: "New session",
  status: "idle",
  target: { kind: "local", working_dir: "/work" },
  sort_order: 0,
  project_sort_order: 0,
  created_at_ms: 1,
  updated_at_ms: 1,
});

type Handlers = Partial<Record<RpcMethod, (params: never) => unknown>>;

async function renderModal(props: Partial<ComponentProps<typeof SessionCreateModal>> = {}, extra: Handlers = {}) {
  const calls: { method: string; params: unknown }[] = [];
  const handlers: Handlers = {
    "workspace.list": () => ({
      workspaces: [ws("w1", "alpha-repo"), ws("w9", "nexum-scratch-1a2b", { is_scratch: true, root_path: "/tmp/nexum-scratch-1a2b" })],
    }),
    "driver.list": () => ({ drivers: [{ driver_id: "claude-code", display_name: "Claude Code", availability: { available: true } } as DriverDescriptor] }),
    "session.list": () => ({ sessions: [] }),
    "pty.list": () => ({ ptys: [] }),
    "attention.list": () => ({ items: [] }),
    "project.list": () => ({ projects: [] }),
    "worktree.list": () => ({ worktrees: [] }),
    "workflow.list": () => ({ runs: [] }),
    "session.create": (p: { workspace_id?: string }) => created(p.workspace_id ?? "w9"),
    ...extra,
  };
  const rpc = (async (method: RpcMethod, params?: unknown) => {
    calls.push({ method, params });
    const handler = handlers[method];
    if (!handler) throw new Error(`unexpected rpc ${method}`);
    return handler(params as never);
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  const envelope: WsServerEnvelope = { seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "1.5", current_seq_id: 1 } };
  store.onEnvelope(envelope);
  await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
  const onCreated = vi.fn();
  render(
    <CoreProvider value={{ store, connection: {} as DaemonConnection }}>
      <SessionCreateModal onClose={vi.fn()} onCreated={onCreated} {...props} />
    </CoreProvider>,
  );
  const dialog = screen.getByRole("dialog", { name: "新規セッション" });
  const input = within(dialog).getByRole("combobox", { name: /を検索/ });
  const options = () => within(within(dialog).getByRole("listbox")).getAllByRole("option");
  const sent = () => calls.filter((c) => c.method === "session.create").map((c) => c.params);
  return { dialog, input, options, sent, onCreated };
}

afterEach(cleanup);

describe("SessionCreateModal", () => {
  it("ワークスペース段階で「ワークスペースなし（Scratch）」を選ぶと workspace_id と worktree_path を省いて作成する", async () => {
    const { dialog, input, options, sent, onCreated } = await renderModal({ initialProjectId: null, initialWorktreePath: "/work/alpha-wt" });
    expect(options().map((o) => o.textContent)).toEqual([expect.stringContaining("alpha-repo"), expect.stringContaining("ワークスペースなし（Scratch）")]);
    expect(within(dialog).queryByText("/tmp/nexum-scratch-1a2b")).toBeNull();

    fireEvent.click(options()[1]);
    expect(within(dialog).getByText("ワークスペースなし")).toBeTruthy();
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onCreated).toHaveBeenCalled());
    expect(sent()).toEqual([{ driver_id: "claude-code", permission_mode: "approval_required" }]);
  });

  it("ワークスペースを選ぶと従来どおり workspace_id と worktree_path を送る", async () => {
    const { input, sent, onCreated } = await renderModal({ initialProjectId: null, initialWorktreePath: "/work/alpha-wt" });
    fireEvent.keyDown(input, { key: "Enter" });
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onCreated).toHaveBeenCalled());
    expect(sent()).toEqual([
      { workspace_id: "w1", driver_id: "claude-code", permission_mode: "approval_required", worktree_path: "/work/alpha-wt" },
    ]);
  });

  it.each<PermissionMode>(["approval_required", "auto_edit", "auto", "full_access", "plan"])(
    "初期アクセス権 %s を選んで作成する",
    async (mode) => {
      const { dialog, input, sent, onCreated } = await renderModal({ initialWorkspaceId: null, initialProjectId: null });
      const select = within(dialog).getByRole("combobox", { name: "アクセス権" }) as HTMLSelectElement;
      expect(select.value).toBe("approval_required");
      expect([...select.options].map((o) => o.value)).toEqual(["approval_required", "auto_edit", "auto", "full_access", "plan"]);
      fireEvent.change(select, { target: { value: mode } });
      expect(Boolean(within(dialog).queryByRole("note"))).toBe(mode === "full_access");
      fireEvent.keyDown(input, { key: "Enter" });
      await vi.waitFor(() => expect(onCreated).toHaveBeenCalled());
      expect(sent()).toEqual([{ driver_id: "claude-code", permission_mode: mode }]);
    },
  );

  it("既存 Scratch ワークスペース ID で開かれても Scratch へ正規化し生名・workspace_id・worktree_path を送らない", async () => {
    const { dialog, input, sent, onCreated } = await renderModal({
      initialWorkspaceId: "w9",
      initialProjectId: null,
      initialWorktreePath: "/tmp/nexum-scratch-1a2b",
    });
    expect(within(dialog).getByText("ワークスペースなし")).toBeTruthy();
    expect(within(dialog).queryByText("nexum-scratch-1a2b")).toBeNull();
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onCreated).toHaveBeenCalled());
    expect(sent()).toEqual([{ driver_id: "claude-code", permission_mode: "approval_required" }]);
  });

  it("initialWorkspaceId が空文字ならワークスペース選択段階から始まり、Escape でキャンセルできる", async () => {
    const onClose = vi.fn();
    const { dialog, input, options } = await renderModal({ initialWorkspaceId: "", onClose });
    expect(options().length).toBe(2);
    fireEvent.keyDown(input, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    fireEvent.mouseDown(dialog.parentElement!);
    expect(onClose).toHaveBeenCalledTimes(2);
  });
});

describe("SessionCreateModal（PC グループ）", () => {
  const peerStatus = () => ({
    local_peer: { peer_id: "pc_a", display_name: "PC_A", detected_lan_urls: [], lan_listener_active: false },
    group: { group_id: "g1", name: "home", role: "owner", coordinator_url: "https://example.invalid", lan_enabled: false, created_at_ms: 1, updated_at_ms: 1 },
    members: [
      { peer_id: "pc_b", display_name: "Desk PC", role: "member", is_self: false, status: "online", workspace_count: 2, session_count: 0,
        drivers: [{ driver_id: "codex", display_name: "Codex", availability: { available: true } }] },
    ],
    peer_workspaces: [
      { peer_id: "pc_b", peer_name: "Desk PC", workspace: ws("peer::pc_b::w5", "remote-repo") },
      { peer_id: "pc_b", peer_name: "Desk PC", workspace: ws("peer::pc_b::w6", "remote-scratch", { is_scratch: true }) },
    ],
    peer_sessions: [],
    peer_attentions: [],
  });
  const peerCreated = (p: { workspace_id: string }) => ({
    ...created(p.workspace_id),
    session_id: "peer::pc_b::s-new",
    driver_id: "codex",
  });

  it("実行先 PC を表示し、プロジェクト段階を飛ばしてピアのワークスペースとドライバーで作成する", async () => {
    const { dialog, input, options, sent, onCreated } = await renderModal(
      { targetPeerId: "pc_b" },
      { "peer_group.status": peerStatus, "session.create": peerCreated },
    );
    expect(within(dialog).getByText("実行先 PC: Desk PC")).toBeTruthy();
    expect(options().map((o) => o.textContent)).toEqual([
      expect.stringContaining("remote-repo"),
      expect.stringContaining("ワークスペースなし（Scratch）"),
    ]);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(options().map((o) => o.textContent)).toEqual([expect.stringContaining("Codex")]);
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onCreated).toHaveBeenCalled());
    expect(sent()).toEqual([{ workspace_id: "peer::pc_b::w5", driver_id: "codex", permission_mode: "approval_required" }]);
  });

  it("実行先 PC 指定時は自端末のプロバイダー設定ボタンを出さない", async () => {
    const { dialog, input, options } = await renderModal(
      { targetPeerId: "pc_b", onOpenProviderSettings: vi.fn() },
      { "peer_group.status": peerStatus, "session.create": peerCreated },
    );
    fireEvent.keyDown(input, { key: "Enter" });
    expect(options().map((o) => o.textContent)).toEqual([expect.stringContaining("Codex")]);
    expect(within(dialog).queryByRole("button", { name: "プロバイダー設定" })).toBeNull();
  });

  it("ピアのワークツリーから開くと worktree_path を送る", async () => {
    const { input, options, sent, onCreated } = await renderModal(
      { targetPeerId: "pc_b", initialWorkspaceId: "peer::pc_b::w5", initialWorktreePath: "/work/remote-repo-wt" },
      { "peer_group.status": peerStatus, "session.create": peerCreated },
    );
    await vi.waitFor(() => expect(options().map((o) => o.textContent)).toEqual([expect.stringContaining("Codex")]));
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onCreated).toHaveBeenCalled());
    expect(sent()).toEqual([
      { workspace_id: "peer::pc_b::w5", driver_id: "codex", permission_mode: "approval_required", worktree_path: "/work/remote-repo-wt" },
    ]);
  });

  it("ピアの Scratch では worktree_path を送らない", async () => {
    const { input, options, sent, onCreated } = await renderModal(
      { targetPeerId: "pc_b", initialWorkspaceId: null, initialWorktreePath: "/work/remote-repo-wt" },
      { "peer_group.status": peerStatus, "session.create": peerCreated },
    );
    await vi.waitFor(() => expect(options().map((o) => o.textContent)).toEqual([expect.stringContaining("Codex")]));
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onCreated).toHaveBeenCalled());
    expect(sent()).toEqual([{ workspace_id: "peer::pc_b::__scratch__", driver_id: "codex", permission_mode: "approval_required" }]);
  });

  it("ピアの Scratch を選ぶとセンチネル付きの workspace_id で作成する", async () => {
    const { options, input, sent, onCreated } = await renderModal(
      { targetPeerId: "pc_b" },
      { "peer_group.status": peerStatus, "session.create": peerCreated },
    );
    fireEvent.click(options()[1]);
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onCreated).toHaveBeenCalled());
    expect(sent()).toEqual([{ workspace_id: "peer::pc_b::__scratch__", driver_id: "codex", permission_mode: "approval_required" }]);
  });

  describe("プロバイダー接続状態", () => {
    const driver = (id: string, name: string) => ({ driver_id: id, display_name: name, availability: { available: true } }) as DriverDescriptor;
    const conn = (id: string, overrides: Partial<ProviderConnectionView>): ProviderConnectionView => ({
      provider_id: id,
      driver_id: id,
      kind: "plan_cli",
      auth_layer: "plan_cli",
      default_display_name: id,
      display_name: id,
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
    });
    const drivers = { "driver.list": () => ({ drivers: [driver("claude-cli", "Claude Code"), driver("acp:codex", "Codex"), driver("acp:gemini", "Gemini")] }) };

    it("無効化したドライバーを除外し、各候補に標準アイコンと認証・導入状態を出す", async () => {
      const openProviderSettings = vi.fn();
      const { dialog, options } = await renderModal(
        { initialWorkspaceId: "w1", initialProjectId: null, onOpenProviderSettings: openProviderSettings },
        {
          ...drivers,
          "provider.connections.list": () => ({
            providers: [
              conn("claude-cli", { auth_status: { status: "unauthenticated", hint: "ログインが必要です" } }),
              conn("acp:codex", { enabled: false }),
              conn("acp:gemini", { installed: false, usable: false, auth_status: { status: "not_installed", expected_command: "gemini" } }),
            ],
            checked_at_ms: 1,
          }),
        },
      );
      await vi.waitFor(() => expect(options()).toHaveLength(2));
      const [claude, gemini] = options();
      expect(claude.textContent).toContain("Claude Code");
      expect(within(claude).getByText("未認証")).toBeTruthy();
      expect(claude.querySelector('[data-model-brand="anthropic"]')).not.toBeNull();
      expect(within(gemini).getByText("未インストール")).toBeTruthy();
      expect(within(dialog).queryByText("Codex")).toBeNull();
      fireEvent.click(within(dialog).getByRole("button", { name: "プロバイダー設定" }));
      expect(openProviderSettings).toHaveBeenCalledTimes(1);
    });

    it("すべてのドライバーが無効なら有効化を促す案内を出す", async () => {
      const { dialog } = await renderModal(
        { initialWorkspaceId: "w1", initialProjectId: null },
        {
          ...drivers,
          "provider.connections.list": () => ({
            providers: ["claude-cli", "acp:codex", "acp:gemini"].map((id) => conn(id, { enabled: false })),
            checked_at_ms: 1,
          }),
        },
      );
      expect(await within(dialog).findByText("有効なドライバーがありません。プロバイダー設定で有効化してください。")).toBeTruthy();
      expect(within(dialog).queryByRole("button", { name: "プロバイダー設定" })).toBeNull();
    });

    it("ピア宛て作成時は接続先プロバイダー状態で無効ドライバー除外と認証バッジを表示し、自端末設定ボタンは出さない", async () => {
      const openProviderSettings = vi.fn();
      const { dialog, options } = await renderModal(
        {
          targetPeerId: "pc_b",
          initialWorkspaceId: "peer::pc_b::w5",
          onOpenProviderSettings: openProviderSettings,
        },
        {
          "peer_group.status": () => ({
            ...peerStatus(),
            members: [
              {
                peer_id: "pc_b",
                display_name: "Workstation B",
                role: "member",
                is_self: false,
                status: "online",
                workspace_count: 1,
                session_count: 0,
                drivers: [driver("claude-cli", "Claude Code"), driver("acp:codex", "Codex")],
              },
            ],
            peer_provider_connections: {
              pc_b: [
                conn("claude-cli", { auth_status: { status: "unauthenticated", hint: "ログインが必要" } }),
                conn("acp:codex", { enabled: false }),
              ],
            },
          }),
          "session.create": peerCreated,
        },
      );
      await vi.waitFor(() => expect(options()).toHaveLength(1));
      expect(options()[0].textContent).toContain("Claude Code");
      expect(within(options()[0]).getByText("未認証")).toBeTruthy();
      expect(within(dialog).queryByText("Codex")).toBeNull();
      expect(within(dialog).queryByRole("button", { name: "プロバイダー設定" })).toBeNull();
    });

    it("ピア側内蔵ハーネスは同一 driver_id のプロバイダ群から利用可能状態・未認証バッジ・全無効除外を集約する", async () => {
      const harnessDriver = driver("nexum-harness", "Nexum Harness");
      const peerMember = (driversList: DriverDescriptor[]) => [
        {
          peer_id: "pc_b",
          display_name: "Workstation B",
          role: "member" as const,
          is_self: false,
          status: "online" as const,
          workspace_count: 1,
          session_count: 0,
          drivers: driversList,
        },
      ];

      // 1. 内蔵ハーネス配下で未認証 API と利用可能 Ollama が混在する場合は利用可能ステータスを優先表示する
      const first = await renderModal(
        { targetPeerId: "pc_b", initialWorkspaceId: "peer::pc_b::w5" },
        {
          "peer_group.status": () => ({
            ...peerStatus(),
            members: peerMember([harnessDriver]),
            peer_provider_connections: {
              pc_b: [
                conn("openai", {
                  driver_id: "nexum-harness",
                  kind: "api_key",
                  auth_layer: "api_key_or_iam",
                  usable: false,
                  auth_status: { status: "unauthenticated", hint: "API キー未設定" },
                }),
                conn("ollama", {
                  driver_id: "nexum-harness",
                  kind: "local",
                  auth_layer: "api_key_or_iam",
                  usable: true,
                  auth_status: { status: "authenticated" },
                }),
              ],
            },
          }),
          "session.create": peerCreated,
        },
      );
      await vi.waitFor(() => expect(first.options()).toHaveLength(1));
      expect(within(first.options()[0]).getByText("認証済み")).toBeTruthy();
      cleanup();

      // 2. 内蔵ハーネス配下の全プロバイダが無効ならドライバー候補から除外する
      const second = await renderModal(
        { targetPeerId: "pc_b", initialWorkspaceId: "peer::pc_b::w5" },
        {
          "peer_group.status": () => ({
            ...peerStatus(),
            members: peerMember([harnessDriver, driver("acp:codex", "Codex")]),
            peer_provider_connections: {
              pc_b: [
                conn("openai", { driver_id: "nexum-harness", kind: "api_key", enabled: false, usable: false }),
                conn("ollama", { driver_id: "nexum-harness", kind: "local", enabled: false, usable: false }),
                conn("acp:codex", { enabled: true, usable: true }),
              ],
            },
          }),
          "session.create": peerCreated,
        },
      );
      await vi.waitFor(() => expect(second.options()).toHaveLength(1));
      expect(second.options()[0].textContent).toContain("Codex");
      expect(within(second.dialog).queryByText("Nexum Harness")).toBeNull();
      cleanup();

      // 3. 内蔵ハーネス配下に有効だが未認証の API プロバイダのみある場合は未認証バッジを表示する
      const third = await renderModal(
        { targetPeerId: "pc_b", initialWorkspaceId: "peer::pc_b::w5" },
        {
          "peer_group.status": () => ({
            ...peerStatus(),
            members: peerMember([harnessDriver]),
            peer_provider_connections: {
              pc_b: [
                conn("openai", {
                  driver_id: "nexum-harness",
                  kind: "api_key",
                  enabled: true,
                  usable: false,
                  auth_status: { status: "unauthenticated", hint: "API キー未設定" },
                }),
                conn("ollama", { driver_id: "nexum-harness", kind: "local", enabled: false, usable: false }),
              ],
            },
          }),
          "session.create": peerCreated,
        },
      );
      await vi.waitFor(() => expect(third.options()).toHaveLength(1));
      expect(within(third.options()[0]).getByText("未認証")).toBeTruthy();
    });
  });
});
