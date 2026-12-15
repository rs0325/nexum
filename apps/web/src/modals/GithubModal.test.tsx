import type { GithubSummaryResult, WorkspaceRecord } from "@nexum/rpc-types";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { RpcCaller } from "../daemon-client/rpc-methods";
import "../i18n";
import GithubModalDefault, { GithubModal, type GithubModalProps } from "./GithubModal";

function ws(id: string, name: string): WorkspaceRecord {
  return {
    workspace_id: id,
    name,
    root_path: `/${name}`,
    is_git_repo: true,
    sort_order: 0,
    is_collapsed: false,
    created_at_ms: 0,
    updated_at_ms: 0,
  };
}

const workspaces = [ws("ws1", "alpha"), ws("ws2", "beta")];

function summary(workspaceId: string): GithubSummaryResult {
  return {
    status: "ready",
    repo_slug: `owner/${workspaceId}`,
    issues: [
      {
        number: 7,
        title: `${workspaceId} の Issue`,
        state: "OPEN",
        url: "https://github.com/owner/repo/issues/7",
        labels: [],
        updated_at: "",
      },
    ],
    milestones: [],
    available_labels: [],
    cached: false,
    fetched_at_ms: 0,
  };
}

function renderModal(overrides: Partial<GithubModalProps> = {}) {
  const rpc = vi.fn(async (_method: string, params: { workspace_id: string }) => summary(params.workspace_id));
  const props: GithubModalProps = {
    workspaces,
    initialWorkspaceId: "ws2",
    rpc: rpc as unknown as RpcCaller,
    onRequestNewSession: vi.fn(),
    onClose: vi.fn(),
    ...overrides,
  };
  return { ...render(<GithubModal {...props} />), rpc, props };
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("GithubModal", () => {
  it("遅延チャンク署名・default export を持ち、初期ワークスペースを表示してピッカーで切り替える", async () => {
    expect(GithubModalDefault).toBe(GithubModal);
    const { rpc } = renderModal();
    expect(screen.getByRole("dialog", { name: "GitHub" })).toBeTruthy();
    expect(document.querySelector('[data-github-modal-root="true"]')).not.toBeNull();
    expect(await screen.findByText("ws2 の Issue")).toBeTruthy();

    const picker = screen.getByRole("combobox", { name: "ワークスペース" }) as HTMLSelectElement;
    expect(picker.value).toBe("ws2");
    fireEvent.change(picker, { target: { value: "ws1" } });
    expect(await screen.findByText("ws1 の Issue")).toBeTruthy();
    expect(rpc).toHaveBeenLastCalledWith("github.summary", expect.objectContaining({ workspace_id: "ws1" }));
  });

  it("初期ワークスペースが一覧に無ければ先頭を表示し、1 件だけならピッカーを出さない", async () => {
    renderModal({ initialWorkspaceId: "missing", workspaces: [workspaces[0]!] });
    expect(await screen.findByText("ws1 の Issue")).toBeTruthy();
    expect(screen.queryByRole("combobox", { name: "ワークスペース" })).toBeNull();
  });

  it("ワークスペースが無いときは選択案内を表示し RPC を呼ばない", () => {
    const { rpc } = renderModal({ workspaces: [], initialWorkspaceId: null });
    expect(screen.getByText("ワークスペースを選択してください。")).toBeTruthy();
    expect(rpc).not.toHaveBeenCalled();
  });

  it("Issue からのセッション作成を委譲して閉じ、URL クリックを onOpenUrl へ渡す", async () => {
    const onOpenUrl = vi.fn();
    const { props } = renderModal({ onOpenUrl });
    const row = (await screen.findByText("ws2 の Issue")).closest("li") as HTMLElement;
    fireEvent.click(within(row).getByRole("link"));
    expect(onOpenUrl).toHaveBeenCalledWith("https://github.com/owner/repo/issues/7");

    fireEvent.click(within(row).getByRole("button", { name: "この Issue からセッション作成" }));
    expect(props.onRequestNewSession).toHaveBeenCalledWith({ workspaceId: "ws2", title: "#7 ws2 の Issue" });
    await waitFor(() => expect(props.onClose).toHaveBeenCalledTimes(1));
  });
});
