import type { WorkspaceRecord } from "@nexum/rpc-types";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import { DaemonRpcError } from "../daemon-client/http";
import i18n from "../i18n";
import WorkspaceRebindModal from "./WorkspaceRebindModal";

const workspace: WorkspaceRecord = {
  workspace_id: "w1",
  name: "alpha-repo",
  root_path: "/repos/alpha-repo",
  is_git_repo: true,
  sort_order: 0,
  is_collapsed: false,
  root_missing: true,
  created_at_ms: 1,
  updated_at_ms: 1,
};

function renderModal(rebind: (params: unknown) => unknown) {
  const calls: { method: string; params: unknown }[] = [];
  const rpc = (async (method: string, params?: unknown) => {
    calls.push({ method, params });
    if (method === "workspace.rebind") return rebind(params);
    if (method === "session.list") return { sessions: [] };
    if (method === "worktree.list") return { worktrees: [] };
    throw new Error(`unexpected rpc ${method}`);
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  const onClose = vi.fn();
  render(
    <CoreProvider value={{ store, connection: {} as DaemonConnection }}>
      <WorkspaceRebindModal workspace={workspace} onClose={onClose} />
    </CoreProvider>,
  );
  return { calls, onClose };
}

describe("WorkspaceRebindModal", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("ja");
  });
  afterEach(cleanup);

  it("旧パスを表示し、新しいパスと名前更新指定で workspace.rebind を呼んで閉じる", async () => {
    const { calls, onClose } = renderModal((params) => ({
      ...workspace,
      root_path: (params as { new_root_path: string }).new_root_path,
      root_missing: undefined,
    }));

    expect(screen.getByRole("dialog", { name: "ワークスペースのディレクトリを再指定" })).toBeTruthy();
    expect(screen.getByDisplayValue("/repos/alpha-repo")).toBeTruthy();
    const submit = screen.getByRole("button", { name: "再指定を適用" }) as HTMLButtonElement;
    expect(submit.disabled).toBe(true);

    fireEvent.change(screen.getByLabelText("新しいディレクトリパス"), { target: { value: " /repos/moved-repo " } });
    fireEvent.click(screen.getByLabelText("新しいフォルダ名に合わせてワークスペース名も更新する"));
    fireEvent.click(submit);

    await vi.waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(calls.find((c) => c.method === "workspace.rebind")?.params).toEqual({
      workspace_id: "w1",
      new_root_path: "/repos/moved-repo",
      update_name: true,
    });
  });

  it("Conflict は登録済みディレクトリの案内を、その他は利用者向け文言を表示して閉じない", async () => {
    let error: unknown = new DaemonRpcError({ code: "conflict", message: "root_path is already registered" });
    const { onClose } = renderModal(() => {
      throw error;
    });

    fireEvent.change(screen.getByLabelText("新しいディレクトリパス"), { target: { value: "/repos/other" } });
    fireEvent.click(screen.getByRole("button", { name: "再指定を適用" }));
    expect((await screen.findByRole("alert")).textContent).toBe(
      "指定されたディレクトリはすでに別のワークスペースとして登録されています。",
    );

    error = new DaemonRpcError({ code: "not_found", message: "path not found: C:\\Users\\someone\\gone" });
    fireEvent.click(screen.getByRole("button", { name: "再指定を適用" }));
    await vi.waitFor(() => expect(screen.getByRole("alert").textContent).not.toContain("登録されています"));
    expect(screen.getByRole("alert").textContent).not.toContain("someone");
    expect(onClose).not.toHaveBeenCalled();
  });

  it("稼働中リソースによる Conflict は登録済みの案内ではなく利用者向け文言を表示する", async () => {
    renderModal(() => {
      throw new DaemonRpcError({
        code: "conflict",
        message: "workspace w1 has active PTY terminals; close them before rebinding",
      });
    });

    fireEvent.change(screen.getByLabelText("新しいディレクトリパス"), { target: { value: "/repos/other" } });
    fireEvent.click(screen.getByRole("button", { name: "再指定を適用" }));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).not.toBe("指定されたディレクトリはすでに別のワークスペースとして登録されています。");
    expect(alert.textContent).toBeTruthy();
  });

  it("Escape で閉じる", () => {
    const { onClose } = renderModal(() => workspace);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalled();
  });

  it("送信中は Escape・背景クリック・閉じるボタン・キャンセルで閉じない", async () => {
    let resolve: (value: unknown) => void = () => {};
    const { onClose } = renderModal(() => new Promise((r) => (resolve = r)));

    fireEvent.change(screen.getByLabelText("新しいディレクトリパス"), { target: { value: "/repos/moved" } });
    fireEvent.click(screen.getByRole("button", { name: "再指定を適用" }));
    await screen.findByRole("button", { name: "更新中…" });

    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.click(screen.getByRole("dialog").parentElement as HTMLElement);
    fireEvent.click(screen.getByRole("button", { name: "閉じる" }));
    fireEvent.click(screen.getByRole("button", { name: "キャンセル" }));
    expect(onClose).not.toHaveBeenCalled();

    resolve({ ...workspace, root_path: "/repos/moved", root_missing: undefined });
    await vi.waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });
});
