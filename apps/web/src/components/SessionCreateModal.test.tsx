import type { DriverDescriptor, PermissionMode, SessionSummary, WorkspaceRecord, WsServerEnvelope } from "@nexum/rpc-types";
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

async function renderModal(props: Partial<ComponentProps<typeof SessionCreateModal>> = {}) {
  const calls: { method: string; params: unknown }[] = [];
  const handlers: Partial<Record<RpcMethod, (params: never) => unknown>> = {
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
