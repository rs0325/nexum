import type {
  DriverDescriptor,
  PeerGroupStatusResult,
  PeerMemberSummary,
  ProjectRecord,
  ProviderConnectionView,
  SessionSummary,
  WorkspaceRecord,
  WsServerEnvelope,
} from "@nexum/rpc-types";
import { Profiler } from "react";
import { act, cleanup, createEvent, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller, RpcMethod } from "../daemon-client";
import "../i18n";
import SidebarDefault, { dropPosition, formatDuration, monogram, moveId, Sidebar, type SidebarProps } from "./Sidebar";

const NOW = Date.UTC(2026, 11, 15, 3, 0, 0);
const MIN = 60_000;

const ws = (id: string, name: string, sortOrder: number, extra: Partial<WorkspaceRecord> = {}): WorkspaceRecord => ({
  workspace_id: id,
  name,
  root_path: `/work/${name}`,
  is_git_repo: true,
  sort_order: sortOrder,
  is_collapsed: false,
  created_at_ms: 1,
  updated_at_ms: 1,
  ...extra,
});

const project = (id: string, name: string, sortOrder: number, extra: Partial<ProjectRecord> = {}): ProjectRecord => ({
  project_id: id,
  name,
  sort_order: sortOrder,
  is_collapsed: false,
  created_at_ms: 1,
  updated_at_ms: 1,
  ...extra,
});

const session = (id: string, workspaceId: string, title: string, extra: Partial<SessionSummary> = {}): SessionSummary => ({
  session_id: id,
  workspace_id: workspaceId,
  driver_id: "claude-code",
  title,
  status: "idle",
  target: { kind: "local", working_dir: "/work" },
  sort_order: 0,
  project_sort_order: 0,
  created_at_ms: 1,
  updated_at_ms: NOW,
  ...extra,
});

const driver = (id: string, name: string, available = true): DriverDescriptor =>
  ({ driver_id: id, display_name: name, availability: { available } }) as DriverDescriptor;

const workspaces = [ws("w1", "alpha-repo", 0), ws("w2", "beta-svc", 1, { is_git_repo: false })];
const projects = [project("p1", "Core Platform", 0, { color: "#EF4444" }), project("p2", "Docs", 1)];
const sessions = [
  session("s1", "w1", "Fix login", {
    status: "running",
    model_override: "claude-opus-4-6",
    reasoning_effort: "high",
    project_id: "p1",
    worktree_path: "/work/alpha-wt",
    last_turn_started_at_ms: NOW - 83_000,
  }),
  session("s2", "w1", "Refactor api", { driver_id: "codex", sort_order: 1, last_output_at_ms: NOW - 5 * MIN }),
  session("s3", "w2", "Write docs", { project_id: "p1", project_sort_order: 1, updated_at_ms: NOW - 2 * 60 * MIN }),
  session("s4", "w2", "Old task", { completed_at_ms: NOW - 1, updated_at_ms: NOW - 3 * 24 * 60 * MIN }),
];

type Handlers = Partial<Record<RpcMethod, (params: never) => unknown>>;

function fakeRpc(overrides: Handlers = {}) {
  const handlers: Handlers = {
    "workspace.list": () => ({ workspaces }),
    "driver.list": () => ({ drivers: [driver("claude-code", "Claude Code"), driver("codex", "Codex"), driver("gone", "Gone", false)] }),
    "session.list": () => ({ sessions }),
    "pty.list": () => ({ ptys: [] }),
    "attention.list": () => ({ items: [] }),
    "project.list": () => ({ projects }),
    "worktree.list": () => ({
      worktrees: [
        { path: "/work/alpha-repo", branch: "develop", is_main: true, is_bare: false, is_detached: false },
        { path: "/work/alpha-wt", branch: "feature/login", is_main: false, is_bare: false, is_detached: false },
      ],
    }),
    "workflow.list": () => ({ runs: [] }),
    "workspace.update": (p: { workspace_id: string; name?: string; is_collapsed?: boolean }) => ({
      ...workspaces.find((w) => w.workspace_id === p.workspace_id)!,
      ...(p.name ? { name: p.name } : {}),
      ...(p.is_collapsed !== undefined ? { is_collapsed: p.is_collapsed } : {}),
    }),
    "workspace.reorder": (p: { workspace_ids: string[] }) => ({
      workspaces: p.workspace_ids.map((id, i) => ({ ...workspaces.find((w) => w.workspace_id === id)!, sort_order: i })),
    }),
    "workspace.delete": () => ({ deleted: true }),
    "project.create": (p: { name: string; color?: string }) => project("p9", p.name, 9, { color: p.color }),
    "project.update": (p: { project_id: string; name?: string; is_collapsed?: boolean }) => ({
      ...projects.find((x) => x.project_id === p.project_id)!,
      ...(p.name ? { name: p.name } : {}),
      ...(p.is_collapsed !== undefined ? { is_collapsed: p.is_collapsed } : {}),
    }),
    "project.delete": () => ({ deleted: true, unassigned_session_ids: ["s1", "s3"] }),
    "session.update": (p: { session_id: string; title?: string; update_project: boolean; project_id?: string }) => {
      const base = sessions.find((s) => s.session_id === p.session_id)!;
      const { project_id: _old, ...rest } = base;
      return { ...rest, ...(p.title ? { title: p.title } : {}), ...(p.update_project ? (p.project_id ? { project_id: p.project_id } : {}) : base.project_id ? { project_id: base.project_id } : {}) };
    },
    "session.set_completed": (p: { session_id: string; completed: boolean }) => ({
      session: { ...sessions.find((s) => s.session_id === p.session_id)!, ...(p.completed ? { completed_at_ms: NOW } : {}) },
    }),
    "session.reorder": (p: { session_ids: string[] }) => ({
      updated: p.session_ids.map((id, i) => ({ session_id: id, sort_order: i, project_sort_order: i })),
    }),
    "session.delete": () => ({ deleted: true }),
    "session.restart": (p: { session_id: string }) => ({
      session: { ...(sessions.find((s) => s.session_id === p.session_id) ?? session(p.session_id, "w1", "Restarted")), status: "idle" as const },
      restarted_runtime: true,
    }),
    "session.create": (p: { workspace_id: string; driver_id: string; project_id?: string }) =>
      session("s-new", p.workspace_id, "New session", { driver_id: p.driver_id, ...(p.project_id ? { project_id: p.project_id } : {}) }),
    ...overrides,
  };
  const calls: { method: string; params: unknown }[] = [];
  const rpc = (async (method: RpcMethod, params?: unknown) => {
    calls.push({ method, params });
    const handler = handlers[method];
    if (!handler) throw new Error(`unexpected rpc ${method}`);
    return handler(params as never);
  }) as RpcCaller;
  return { rpc, calls };
}

function connected(seqId: number): WsServerEnvelope {
  return { seq_id: seqId, timestamp_ms: seqId, event: { type: "connected", server_version: "1.5", current_seq_id: seqId } };
}

async function renderSidebar(overrides: Handlers = {}, props: Partial<SidebarProps> = {}, waitForText = "develop") {
  const fake = fakeRpc(overrides);
  const store = new CoreStore(fake.rpc);
  store.onEnvelope(connected(1));
  await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
  const onOpen = vi.fn();
  const onOpenGlossary = vi.fn();
  render(
    <CoreProvider value={{ store, connection: { callRpc: fake.rpc } as unknown as DaemonConnection }}>
      <Sidebar onOpen={onOpen} onOpenGlossary={onOpenGlossary} {...props} />
    </CoreProvider>,
  );
  await screen.findByText(waitForText);
  const sent = (method: string) => fake.calls.filter((c) => c.method === method).map((c) => c.params);
  return { store, onOpen, onOpenGlossary, sent };
}

const titles = () => [...document.querySelectorAll(".nx-sb-session-title-text")].map((el) => el.textContent);
const card = (title: string) => screen.getByText(title).closest("li")!;
const groupHeader = (name: string) => screen.getByText(name, { selector: ".nx-sb-group-name" }).closest(".nx-sb-group-header")! as HTMLElement;
const search = () => screen.getByRole("searchbox", { name: "セッションを検索…" });
const paletteInput = (dialog: HTMLElement) => within(dialog).getByRole("combobox", { name: /を検索/ });
/** 折りたたみ後もアニメーションのため DOM に残るので、`Collapsible` の閉状態で判定する。 */
const collapsedText = (text: string) => screen.getByText(text).closest(".nx-collapsible")?.getAttribute("aria-hidden") === "true";
const dataTransfer = () => ({ setData: vi.fn(), effectAllowed: "", dropEffect: "" });
/** jsdom は寸法を持たないため、上下半分判定用に行の位置を与える。 */
const placeRow = (el: Element, top: number) =>
  vi.spyOn(el, "getBoundingClientRect").mockReturnValue({ top, height: 20, bottom: top + 20, left: 0, right: 200, width: 200, x: 0, y: top } as DOMRect);
/** jsdom には DragEvent が無く clientY が落ちるため、座標を後付けしたイベントを送る。 */
const dragAt = (type: "dragOver" | "drop", el: Element, dt: object, clientY: number) => {
  const event = createEvent[type](el, { dataTransfer: dt });
  Object.defineProperty(event, "clientY", { value: clientY });
  fireEvent(el, event);
};

describe("Sidebar v1.5", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"] });
    vi.setSystemTime(NOW);
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("モノグラム・稼働時間・並べ替えの補助関数", () => {
    expect(monogram("alpha-repo")).toBe("AR");
    expect(monogram("nexum")).toBe("NE");
    expect(monogram("コア基盤")).toBe("コア");
    expect(formatDuration(83_000)).toBe("01:23");
    expect(formatDuration(3_723_000)).toBe("1:02:03");
    expect(moveId(["a", "b", "c"], "c", "a", false)).toEqual(["c", "a", "b"]);
    expect(moveId(["a", "b", "c"], "a", "b", true)).toEqual(["b", "a", "c"]);
    expect(dropPosition(105, { top: 100, height: 20 })).toBe("before");
    expect(dropPosition(115, { top: 100, height: 20 })).toBe("after");
    expect(dropPosition(0, { top: 0, height: 0 })).toBe("after");
  });

  it("ワークスペース別に進行中セッションを並び順で表示し、ブランチ・モデルアイコン・稼働時間・経過時間を示す", async () => {
    await renderSidebar();
    expect(titles()).toEqual(["Fix login", "Refactor api", "Write docs"]);
    expect(within(groupHeader("alpha-repo")).getByText("develop")).toBeTruthy();
    expect(within(groupHeader("alpha-repo")).getByText("2")).toBeTruthy();

    const fix = card("Fix login");
    expect(within(fix).getByText("feature/login")).toBeTruthy();
    expect(fix.querySelector("[data-model-brand]")?.getAttribute("data-model-brand")).toBe("anthropic");
    expect(card("Refactor api").querySelector("[data-model-brand]")?.getAttribute("data-model-brand")).toBe("openai");
    expect(within(fix).getByText("作業中 01:23")).toBeTruthy();
    act(() => vi.advanceTimersByTime(2000));
    expect(within(fix).getByText("作業中 01:25")).toBeTruthy();

    const elapsed = within(card("Refactor api")).getByText("5分");
    expect(elapsed.getAttribute("title")).toBe(new Date(NOW - 5 * MIN).toLocaleString("ja"));
    expect(within(card("Write docs")).getByText("2時間")).toBeTruthy();
  });

  it("最上部の検索欄でタイトル・ブランチ・ドライバー・WS 名・プロジェクト名を横断して絞り込み、クリアできる", async () => {
    await renderSidebar();
    const cases: [string, (string | null)[]][] = [
      ["feature/login", ["Fix login"]],
      ["codex", ["Refactor api"]],
      ["beta", ["Write docs"]],
      ["core", ["Fix login", "Write docs"]],
      ["core docs", ["Write docs"]],
      ["REFACTOR", ["Refactor api"]],
    ];
    for (const [query, expected] of cases) {
      fireEvent.change(search(), { target: { value: query } });
      expect(titles()).toEqual(expected);
    }
    // 一致があれば完了済みタブの件数にも反映する
    fireEvent.change(search(), { target: { value: "old" } });
    expect(screen.getByRole("tab", { name: "完了済み (1)" })).toBeTruthy();
    expect(screen.getByText("一致するセッションはありません。")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "検索をクリア" }));
    expect(titles()).toHaveLength(3);
    fireEvent.change(search(), { target: { value: "login" } });
    fireEvent.keyDown(search(), { key: "Escape" });
    expect((search() as HTMLInputElement).value).toBe("");
  });

  it("進行中 ⇔ 完了済みを切り替え、完了済みの経過日数を表示する", async () => {
    await renderSidebar();
    expect(screen.getByRole("tab", { name: "進行中 (3)" }).getAttribute("aria-selected")).toBe("true");
    fireEvent.click(screen.getByRole("tab", { name: "完了済み (1)" }));
    expect(titles()).toEqual(["Old task"]);
    expect(within(card("Old task")).getByText("3日")).toBeTruthy();
  });

  it("プロジェクト別では別 WS のセッションを横断集約し、WS 名バッジと「プロジェクトなし」グループを表示して切替を保存する", async () => {
    const { store } = await renderSidebar();
    fireEvent.click(screen.getByRole("button", { name: "プロジェクト別" }));
    expect(store.getState().sidebarGroupMode).toBe("project");
    expect(localStorage.getItem([...Object.keys(localStorage)].find((k) => k.endsWith("sidebarGroupMode"))!)).toBe("project");

    const names = [...document.querySelectorAll(".nx-sb-group-name")].map((el) => el.textContent);
    expect(names).toEqual(["Core Platform", "Docs", "プロジェクトなし"]);
    const core = groupHeader("Core Platform").closest(".nx-sb-group")!;
    expect([...core.querySelectorAll(".nx-sb-session-title-text")].map((el) => el.textContent)).toEqual(["Fix login", "Write docs"]);
    expect(within(card("Write docs")).getByText("beta-svc")).toBeTruthy();
    const none = groupHeader("プロジェクトなし").closest(".nx-sb-group")!;
    expect(within(none as HTMLElement).getByText("Refactor api")).toBeTruthy();

    // 「プロジェクトなし」はローカルで折り畳む
    fireEvent.click(within(groupHeader("プロジェクトなし")).getByRole("button", { name: "折りたたむ" }));
    expect(collapsedText("Refactor api")).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "ワークスペース別" }));
    expect(screen.getByText("alpha-repo")).toBeTruthy();
  });

  it("シェブロンで WS を折り畳んで永続化し、検索中は一致グループを自動展開する", async () => {
    const { sent } = await renderSidebar();
    fireEvent.click(within(groupHeader("alpha-repo")).getByRole("button", { name: "折りたたむ" }));
    await vi.waitFor(() => expect(collapsedText("Fix login")).toBe(true));
    expect(sent("workspace.update")).toEqual([{ workspace_id: "w1", is_collapsed: true }]);
    fireEvent.change(search(), { target: { value: "login" } });
    expect(titles()).toEqual(["Fix login"]);
    expect(collapsedText("Fix login")).toBe(false);
  });

  it("⋯ メニューの上へ/下へとドラッグ＆ドロップで WS・セッションを並べ替える", async () => {
    const { sent, store } = await renderSidebar();
    fireEvent.click(within(card("Refactor api")).getByRole("button", { name: "Refactor api の操作" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: "上へ移動" }));
    await vi.waitFor(() => expect(sent("session.reorder")).toEqual([{ scope: "workspace", workspace_id: "w1", session_ids: ["s2", "s1"] }]));
    await vi.waitFor(() => expect(titles().slice(0, 2)).toEqual(["Refactor api", "Fix login"]));

    const dt = dataTransfer();
    placeRow(groupHeader("beta-svc"), 100);
    fireEvent.dragStart(groupHeader("alpha-repo"), { dataTransfer: dt });
    expect(dt.setData).toHaveBeenCalledWith("application/x-nexum-sidebar", JSON.stringify({ kind: "workspace", id: "w1", groupKey: "ws:w1" }));
    dragAt("dragOver", groupHeader("beta-svc"), dt, 104);
    expect(groupHeader("beta-svc").dataset.drop).toBe("before");
    dragAt("dragOver", groupHeader("beta-svc"), dt, 116);
    expect(groupHeader("beta-svc").dataset.drop).toBe("after");
    dragAt("drop", groupHeader("beta-svc"), dt, 116);
    expect(groupHeader("beta-svc").dataset.drop).toBeUndefined();
    await vi.waitFor(() => expect(store.getState().workspaceOrder).toEqual(["w2", "w1"]));
    expect(sent("workspace.reorder")).toEqual([{ workspace_ids: ["w2", "w1"] }]);

    placeRow(card("Refactor api"), 200);
    fireEvent.dragStart(card("Fix login"), { dataTransfer: dt });
    dragAt("dragOver", card("Refactor api"), dt, 202);
    expect(card("Refactor api").dataset.drop).toBe("before");
    dragAt("drop", card("Refactor api"), dt, 202);
    await vi.waitFor(() => expect(sent("session.reorder")[1]).toEqual({ scope: "workspace", workspace_id: "w1", session_ids: ["s1", "s2"] }));
  });

  it("プロジェクト別で別プロジェクトへドロップするとプロジェクトを移してから並べ替える", async () => {
    const { sent } = await renderSidebar();
    fireEvent.click(screen.getByRole("button", { name: "プロジェクト別" }));
    const dt = dataTransfer();
    fireEvent.dragStart(card("Refactor api"), { dataTransfer: dt });
    fireEvent.dragOver(groupHeader("Docs"), { dataTransfer: dt });
    expect(groupHeader("Docs").dataset.drop).toBe("inside");
    fireEvent.drop(groupHeader("Docs"), { dataTransfer: dt });
    await vi.waitFor(() => expect(sent("session.reorder")).toEqual([{ scope: "project", project_id: "p2", session_ids: ["s2"] }]));
    expect(sent("session.update")).toEqual([
      { session_id: "s2", update_project: true, project_id: "p2", update_model: false, update_reasoning_effort: false },
    ]);
  });

  it("セッションの右クリックメニューでリネーム・プロジェクト移動・完了・辞書・停止・削除を行う", async () => {
    const { sent, onOpenGlossary, onOpen } = await renderSidebar({ "session.stop": () => ({ stopped: true }) });
    vi.spyOn(window, "confirm").mockReturnValue(true);

    fireEvent.contextMenu(card("Fix login"), { clientX: 10, clientY: 20 });
    fireEvent.click(await screen.findByRole("menuitem", { name: "名前を変更" }));
    const input = screen.getByRole("textbox", { name: "名前を変更" });
    fireEvent.change(input, { target: { value: "Fix login flow" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(await screen.findByText("Fix login flow")).toBeTruthy();
    expect(sent("session.update")[0]).toEqual({
      session_id: "s1",
      title: "Fix login flow",
      update_project: false,
      update_model: false,
      update_reasoning_effort: false,
    });

    fireEvent.contextMenu(card("Refactor api"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "プロジェクトへ移動" }));
    expect(((await screen.findByRole("menuitem", { name: "プロジェクトなし" })) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(await screen.findByRole("menuitem", { name: "Docs" }));
    await vi.waitFor(() => expect(sent("session.update")[1]).toMatchObject({ session_id: "s2", update_project: true, project_id: "p2" }));

    fireEvent.contextMenu(card("Write docs"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "完了済みに移動" }));
    await vi.waitFor(() => expect(screen.queryByText("Write docs")).toBeNull());
    expect(sent("session.set_completed")).toEqual([{ session_id: "s3", completed: true }]);
    expect(screen.getByRole("tab", { name: "完了済み (2)" })).toBeTruthy();

    fireEvent.contextMenu(card("Refactor api"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "このスコープの辞書" }));
    expect(onOpenGlossary).toHaveBeenCalledWith({ scope: "session", workspace_id: "w1", session_id: "s2", project_id: "p2" });

    fireEvent.contextMenu(card("Refactor api"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "開く" }));
    expect(onOpen).toHaveBeenCalledWith("w1", { kind: "session", sessionId: "s2" });

    fireEvent.contextMenu(card("Fix login flow"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "実行停止" }));
    await vi.waitFor(() => expect(sent("session.stop")).toEqual([{ session_id: "s1" }]));

    fireEvent.contextMenu(card("Fix login flow"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "セッションを削除" }));
    await vi.waitFor(() => expect(screen.queryByText("Fix login flow")).toBeNull());
    expect(window.confirm).toHaveBeenCalledWith("セッション「Fix login flow」を削除しますか？");
    expect(sent("session.delete")).toEqual([{ session_id: "s1", force_stop: true }]);
  });

  it("WS メニューで名前編集・パスコピー・辞書・削除（確認付き）を行う", async () => {
    const { sent, onOpenGlossary } = await renderSidebar();
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });

    fireEvent.contextMenu(groupHeader("alpha-repo"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "名前を変更" }));
    const input = screen.getByRole("textbox", { name: "名前を変更" });
    fireEvent.change(input, { target: { value: "alpha" } });
    fireEvent.blur(input);
    expect(await screen.findByText("alpha", { selector: ".nx-sb-group-name" })).toBeTruthy();
    expect(sent("workspace.update")).toEqual([{ workspace_id: "w1", name: "alpha" }]);

    fireEvent.click(within(groupHeader("beta-svc")).getByRole("button", { name: "beta-svc の操作" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: "パスをコピー" }));
    expect(writeText).toHaveBeenCalledWith("/work/beta-svc");

    fireEvent.contextMenu(groupHeader("beta-svc"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "このスコープの辞書" }));
    expect(onOpenGlossary).toHaveBeenCalledWith({ scope: "workspace", workspace_id: "w2" });

    const confirm = vi.spyOn(window, "confirm").mockReturnValueOnce(false).mockReturnValueOnce(true);
    for (let i = 0; i < 2; i++) {
      fireEvent.contextMenu(groupHeader("beta-svc"));
      fireEvent.click(await screen.findByRole("menuitem", { name: "ワークスペースを削除" }));
    }
    await vi.waitFor(() => expect(screen.queryByText("beta-svc")).toBeNull());
    expect(confirm).toHaveBeenCalledTimes(2);
    expect(sent("workspace.delete")).toEqual([{ workspace_id: "w2" }]);
  });

  it("プロジェクトをモーダルで作成・編集し、削除時はセッションを「プロジェクトなし」へ退避する", async () => {
    const { sent } = await renderSidebar();
    fireEvent.click(screen.getByRole("button", { name: "プロジェクト別" }));
    fireEvent.click(screen.getByRole("button", { name: "プロジェクト作成" }));
    const dialog = await screen.findByRole("dialog", { name: "プロジェクトを作成" }, { timeout: 3000 });
    expect(dialog.hasAttribute("data-project-manage-modal-root")).toBe(true);
    fireEvent.change(within(dialog).getByLabelText("プロジェクト名"), { target: { value: "Infra" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "#10B981" }));
    fireEvent.change(within(dialog).getByLabelText(/説明/), { target: { value: "クラウド基盤" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "作成" }));
    expect(await screen.findByText("Infra", { selector: ".nx-sb-group-name" })).toBeTruthy();
    expect(sent("project.create")).toEqual([{ name: "Infra", color: "#10B981", description: "クラウド基盤" }]);

    fireEvent.contextMenu(groupHeader("Core Platform"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "プロジェクトを編集" }));
    const edit = await screen.findByRole("dialog", { name: "プロジェクトを編集" }, { timeout: 3000 });
    expect((within(edit).getByLabelText("プロジェクト名") as HTMLInputElement).value).toBe("Core Platform");
    expect(within(edit).getByRole("button", { name: "#EF4444" }).getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(within(edit).getByRole("button", { name: "閉じる" }));

    vi.spyOn(window, "confirm").mockReturnValue(true);
    fireEvent.contextMenu(groupHeader("Core Platform"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "プロジェクトを削除" }));
    await vi.waitFor(() => expect(screen.queryByText("Core Platform")).toBeNull());
    const none = groupHeader("プロジェクトなし").closest(".nx-sb-group") as HTMLElement;
    expect(within(none).getByText("Fix login")).toBeTruthy();
    expect(within(none).getByText("Write docs")).toBeTruthy();
    expect(sent("project.delete")).toEqual([{ project_id: "p1" }]);
  });

  it("コマンドパレット風モーダルで WS → プロジェクト → ドライバーを選んでセッションを作成し、開く", async () => {
    const { sent, onOpen } = await renderSidebar();
    fireEvent.click(screen.getByRole("button", { name: "新規セッション" }));
    const dialog = await screen.findByRole("dialog", { name: "新規セッション" }, { timeout: 3000 });
    expect(dialog.hasAttribute("data-session-create-modal-root")).toBe(true);
    const input = paletteInput(dialog);
    expect(within(dialog).getByText("/work/alpha-repo")).toBeTruthy();
    expect(within(dialog).getByText("Ctrl+1")).toBeTruthy();
    expect(within(dialog).getByText("移動")).toBeTruthy();

    fireEvent.change(input, { target: { value: "beta" } });
    expect(within(within(dialog).getByRole("listbox")).getAllByRole("option").map((o) => o.textContent)).toEqual([expect.stringContaining("beta-svc")]);
    fireEvent.keyDown(input, { key: "Enter" });

    // プロジェクト段階: Backspace で戻れる
    expect(within(dialog).getByText("プロジェクトなし")).toBeTruthy();
    fireEvent.keyDown(input, { key: "Backspace" });
    expect(within(dialog).getByText("/work/alpha-repo")).toBeTruthy();
    fireEvent.keyDown(input, { key: "2", ctrlKey: true });
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(within(within(dialog).getByRole("listbox")).getAllByRole("option")[1].getAttribute("aria-selected")).toBe("true");
    fireEvent.keyDown(input, { key: "Enter" });

    // ドライバー段階: 利用不可は選べない
    const unavailable = within(dialog).getByRole("option", { name: /Gone/ });
    expect(unavailable.getAttribute("aria-disabled")).toBe("true");
    fireEvent.click(unavailable);
    expect(sent("session.create")).toEqual([]);
    fireEvent.keyDown(input, { key: "2", ctrlKey: true });
    await vi.waitFor(() => expect(onOpen).toHaveBeenCalledWith("w2", { kind: "session", sessionId: "s-new" }));
    expect(sent("session.create")).toEqual([{ workspace_id: "w2", driver_id: "codex", permission_mode: "approval_required", project_id: "p2" }]);
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("グループの + は所属を初期選択してモーダルを開き、Esc で閉じる", async () => {
    const { sent } = await renderSidebar();
    fireEvent.click(within(groupHeader("alpha-repo")).getByRole("button", { name: "alpha-repo に新規セッション" }));
    let dialog = await screen.findByRole("dialog", { name: "新規セッション" }, { timeout: 3000 });
    expect(within(dialog).getByText("プロジェクトなし")).toBeTruthy();
    fireEvent.keyDown(paletteInput(dialog), { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "プロジェクト別" }));
    fireEvent.click(within(groupHeader("Docs")).getByRole("button", { name: "Docs に新規セッション" }));
    dialog = await screen.findByRole("dialog", { name: "新規セッション" }, { timeout: 3000 });
    const input = paletteInput(dialog);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(within(dialog).getByText("Claude Code")).toBeTruthy();
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(sent("session.create")).toEqual([{ workspace_id: "w1", driver_id: "claude-code", permission_mode: "approval_required", project_id: "p2" }]));
  });

  it("作成モーダルのドライバー段階からプロバイダー設定を開くとモーダルを閉じて onOpenProviderSettings を呼ぶ", async () => {
    const onOpenProviderSettings = vi.fn();
    await renderSidebar({}, { onOpenProviderSettings });
    fireEvent.click(within(groupHeader("alpha-repo")).getByRole("button", { name: "alpha-repo に新規セッション" }));
    const dialog = await screen.findByRole("dialog", { name: "新規セッション" }, { timeout: 3000 });
    fireEvent.keyDown(paletteInput(dialog), { key: "Enter" });
    fireEvent.click(within(dialog).getByRole("button", { name: "プロバイダー設定" }));
    expect(onOpenProviderSettings).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("IME 変換中の Enter では名前変更を確定せず、モーダルの候補も選ばない", async () => {
    const { sent } = await renderSidebar();
    fireEvent.contextMenu(card("Fix login"), { clientX: 10, clientY: 20 });
    fireEvent.click(await screen.findByRole("menuitem", { name: "名前を変更" }));
    const rename = screen.getByRole("textbox", { name: "名前を変更" });
    fireEvent.change(rename, { target: { value: "ログイン修正" } });
    fireEvent.keyDown(rename, { key: "Enter", isComposing: true });
    expect(screen.getByRole("textbox", { name: "名前を変更" })).toBe(rename);
    expect(sent("session.update")).toEqual([]);
    fireEvent.keyDown(rename, { key: "Escape" });

    fireEvent.click(screen.getByRole("button", { name: "新規セッション" }));
    const dialog = await screen.findByRole("dialog", { name: "新規セッション" }, { timeout: 3000 });
    const input = paletteInput(dialog);
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    expect(within(dialog).getByText("/work/alpha-repo")).toBeTruthy();
    fireEvent.keyDown(input, { key: "Escape", isComposing: true });
    expect(screen.getByRole("dialog", { name: "新規セッション" })).toBe(dialog);
  });

  it("名前変更欄からのドラッグは並べ替えを始めず、ドロップ先から出るとハイライトを外す", async () => {
    const { sent } = await renderSidebar();
    const dataTransfer = { setData: vi.fn(), effectAllowed: "" };
    fireEvent.dragStart(groupHeader("alpha-repo"), { dataTransfer });
    fireEvent.dragOver(groupHeader("beta-svc"), { dataTransfer });
    expect(groupHeader("beta-svc").dataset.drop).toBe("after");
    fireEvent.dragLeave(groupHeader("beta-svc"), { dataTransfer, relatedTarget: document.body });
    expect(groupHeader("beta-svc").dataset.drop).toBeUndefined();
    fireEvent.dragEnd(groupHeader("alpha-repo"), { dataTransfer });

    fireEvent.contextMenu(card("Fix login"), { clientX: 10, clientY: 20 });
    fireEvent.click(await screen.findByRole("menuitem", { name: "名前を変更" }));
    fireEvent.dragStart(screen.getByRole("textbox", { name: "名前を変更" }), { dataTransfer });
    fireEvent.drop(card("Refactor api"), { dataTransfer });
    expect(sent("session.reorder")).toEqual([]);
  });

  it("プロジェクト未対応のデーモンでもワークスペース別に表示し、引継ぎボタンは設定モーダルへ移したため置かない", async () => {
    await renderSidebar({ "project.list": () => Promise.reject(new Error("method not found")) });
    expect(titles()).toHaveLength(3);
    expect(screen.queryByRole("button", { name: "会話を引き継ぐ" })).toBeNull();
    expect(document.querySelectorAll(".nx-sb-toolbar > button")).toHaveLength(3);
  });

  it("ルートに遅延分離用の属性を持ち、default export でも同じコンポーネントを公開する", async () => {
    await renderSidebar();
    expect(SidebarDefault).toBe(Sidebar);
    expect(document.querySelector("aside.nx-sb")?.getAttribute("data-sidebar-root")).toBe("true");
    const workspaceMode = screen.getByRole("button", { name: "ワークスペース別" });
    expect(workspaceMode.textContent).toBe("ワークスペース");
    expect(workspaceMode.getAttribute("title")).toBe("ワークスペース別");
    expect(screen.getByRole("button", { name: "新規セッション" }).textContent).toBe("新規セッション");
  });

  it("Scratch ワークスペースは固定名で表示し、一時パスとパス・削除系メニューを出さない", async () => {
    const scratch = ws("w9", "nexum-scratch-1a2b", 2, { root_path: "/tmp/nexum-scratch-1a2b", is_git_repo: false, is_scratch: true });
    await renderSidebar({
      "workspace.list": () => ({ workspaces: [...workspaces, scratch] }),
      "session.list": () => ({ sessions: [...sessions, session("s9", "w9", "Scratch idea")] }),
    });
    const header = groupHeader("ワークスペースなし");
    expect(screen.queryByText("nexum-scratch-1a2b")).toBeNull();
    expect(document.querySelector('[title="/tmp/nexum-scratch-1a2b"]')).toBeNull();
    expect(card("Scratch idea").querySelector(".nx-sb-mono")?.getAttribute("title")).toBe("ワークスペースなし");

    fireEvent.click(within(header).getByRole("button", { name: "ワークスペースなし の操作" }));
    const labels = (await screen.findAllByRole("menuitem")).map((item) => item.textContent);
    expect(labels).toEqual(expect.arrayContaining(["新規セッション", "上へ移動", "折りたたむ"]));
    expect(screen.queryByRole("menuitem", { name: "名前を変更" })).toBeNull();
    expect(screen.queryByRole("menuitem", { name: "パスをコピー" })).toBeNull();
    expect(screen.queryByRole("menuitem", { name: "ワークスペースを削除" })).toBeNull();
  });

  it("ディレクトリ消失中のワークスペースに警告バッジと再指定メニューを出し、Scratch には出さない", async () => {
    const onRebindWorkspace = vi.fn();
    const scratch = ws("w9", "nexum-scratch-1a2b", 2, { is_git_repo: false, is_scratch: true, root_missing: true });
    await renderSidebar(
      {
        "workspace.list": () => ({ workspaces: [ws("w1", "alpha-repo", 0, { root_missing: true }), workspaces[1], scratch] }),
      },
      { onRebindWorkspace },
    );

    const badge = within(groupHeader("alpha-repo")).getByRole("img", { name: "消失" });
    expect(badge.getAttribute("data-root-missing")).toBe("true");
    expect(badge.getAttribute("title")).toBe("ワークスペースディレクトリが見つかりません");
    expect(groupHeader("beta-svc").querySelector("[data-root-missing]")).toBeNull();
    expect(groupHeader("ワークスペースなし").querySelector("[data-root-missing]")).toBeNull();

    fireEvent.contextMenu(groupHeader("alpha-repo"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "ディレクトリを再指定…" }));
    expect(onRebindWorkspace).toHaveBeenCalledWith("w1");

    fireEvent.contextMenu(groupHeader("beta-svc"));
    await screen.findByRole("menuitem", { name: "パスをコピー" });
    expect(screen.queryByRole("menuitem", { name: "ディレクトリを再指定…" })).toBeNull();
  });

  it("Scratch ボタンは onNewScratchSession を優先し、未指定ならワークスペースなしでセッションを作成する", async () => {
    const onNewScratchSession = vi.fn();
    await renderSidebar({}, { onNewScratchSession });
    fireEvent.click(screen.getByRole("button", { name: "ワークスペースなしで新規セッション" }));
    expect(onNewScratchSession).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog")).toBeNull();
    cleanup();

    const { sent, onOpen } = await renderSidebar({
      "session.create": (p: { driver_id: string }) => session("s-new", "w9", "New session", { driver_id: p.driver_id }),
    });
    fireEvent.click(screen.getByRole("button", { name: "ワークスペースなしで新規セッション" }));
    const dialog = await screen.findByRole("dialog", { name: "新規セッション" }, { timeout: 3000 });
    expect(within(dialog).getByText("ワークスペースなし")).toBeTruthy();
    const input = paletteInput(dialog);
    fireEvent.change(input, { target: { value: "プロジェクトなし" } });
    fireEvent.keyDown(input, { key: "Enter" });
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onOpen).toHaveBeenCalledWith("w9", { kind: "session", sessionId: "s-new" }));
    expect(sent("session.create")).toEqual([{ driver_id: "claude-code", permission_mode: "approval_required" }]);
  });

  it("既存 Scratch グループの「新規セッション」操作でも生名を出さず Scratch 作成する", async () => {
    const scratch = ws("w9", "nexum-scratch-1a2b", 2, { root_path: "/tmp/nexum-scratch-1a2b", is_git_repo: false, is_scratch: true });
    const { sent, onOpen } = await renderSidebar({
      "workspace.list": () => ({ workspaces: [...workspaces, scratch] }),
      "session.list": () => ({ sessions: [...sessions, session("s9", "w9", "Scratch idea")] }),
      "session.create": (p: { driver_id: string }) => session("s-new-scratch", "w9", "New scratch", { driver_id: p.driver_id }),
    });
    const header = groupHeader("ワークスペースなし");
    fireEvent.click(within(header).getByRole("button", { name: "ワークスペースなし の操作" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: "新規セッション" }));
    const dialog = await screen.findByRole("dialog", { name: "新規セッション" }, { timeout: 3000 });
    expect(within(dialog).getByText("ワークスペースなし")).toBeTruthy();
    expect(within(dialog).queryByText("nexum-scratch-1a2b")).toBeNull();
    const input = paletteInput(dialog);
    fireEvent.change(input, { target: { value: "プロジェクトなし" } });
    fireEvent.keyDown(input, { key: "Enter" });
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onOpen).toHaveBeenCalledWith("w9", { kind: "session", sessionId: "s-new-scratch" }));
    expect(sent("session.create")).toEqual([{ driver_id: "claude-code", permission_mode: "approval_required" }]);
  });

  it("ワークスペース 0 件でも新規セッションと Scratch ボタンから作成できる", async () => {
    const { sent, onOpen } = await renderSidebar(
      {
        "workspace.list": () => ({ workspaces: [] }),
        "session.list": () => ({ sessions: [] }),
        "project.list": () => ({ projects: [] }),
        "session.create": (p: { driver_id: string }) => session("s-zero", "w9", "Zero WS", { driver_id: p.driver_id }),
      },
      {},
      "ワークスペースが登録されていません。",
    );
    const newBtn = screen.getByRole("button", { name: "新規セッション" }) as HTMLButtonElement;
    expect(newBtn.disabled).toBe(false);
    fireEvent.click(newBtn);
    const dialog = await screen.findByRole("dialog", { name: "新規セッション" }, { timeout: 3000 });
    const input = paletteInput(dialog);
    fireEvent.keyDown(input, { key: "Enter" });
    fireEvent.keyDown(input, { key: "Enter" });
    fireEvent.keyDown(input, { key: "Enter" });
    await vi.waitFor(() => expect(onOpen).toHaveBeenCalledWith("w9", { kind: "session", sessionId: "s-zero" }));
    expect(sent("session.create")).toEqual([{ driver_id: "claude-code", permission_mode: "approval_required" }]);
  });

  it("グループの折りたたみは Collapsible で滑らかに開閉し、閉状態を aria-hidden と inert で同期する", async () => {
    await renderSidebar();
    const header = groupHeader("alpha-repo");
    const toggle = within(header).getByRole("button", { name: "折りたたむ" });
    const region = card("Fix login").closest(".nx-collapsible")!;
    expect(toggle.getAttribute("aria-controls")).toBe(region.id);
    expect(region.getAttribute("data-open")).toBe("true");
    expect(header.querySelector(".nx-collapsible-chevron")?.getAttribute("data-open")).toBe("true");

    fireEvent.click(toggle);
    await vi.waitFor(() => expect(region.getAttribute("data-open")).toBe("false"));
    expect(region.getAttribute("aria-hidden")).toBe("true");
    expect(region.hasAttribute("inert")).toBe(true);
    expect(header.querySelector(".nx-collapsible-chevron")?.getAttribute("data-open")).toBe("false");

    fireEvent.click(within(header).getByRole("button", { name: "展開" }));
    await vi.waitFor(() => expect(region.getAttribute("data-open")).toBe("true"));
    expect(region.getAttribute("aria-hidden")).toBe("false");
    expect(region.hasAttribute("inert")).toBe(false);
  });

  it("セッション行にモデル表示名と Effort を示し、モデル未指定はドライバー名を示す", async () => {
    await renderSidebar();
    expect(card("Fix login").querySelector(".nx-sb-model")?.textContent).toBe("Claude Opus 4.6 · High");
    expect(card("Refactor api").querySelector(".nx-sb-model")?.textContent).toBe("Codex");
  });

  it("セッション行のモデル表示にドライバー・モデル・Effort（未指定は Default）のツールチップを出す", async () => {
    await renderSidebar();
    expect(card("Fix login").querySelector<HTMLElement>(".nx-sb-model")?.title).toBe("Claude Code · Claude Opus 4.6 · High");
    expect(card("Refactor api").querySelector<HTMLElement>(".nx-sb-model")?.title).toBe("Codex · Codex（既定） · Default");
  });

  it("プロバイダー接続の既定値が判明していれば、モデル未指定の行に具体的な既定モデルと推論レベルを示す", async () => {
    const codex: ProviderConnectionView = {
      provider_id: "codex",
      driver_id: "codex",
      kind: "plan_cli",
      auth_layer: "plan_cli",
      default_display_name: "Codex",
      display_name: "Codex",
      enabled: true,
      usable: true,
      installed: true,
      update_supported: false,
      usage_access_enabled: true,
      has_api_key: false,
      auth_status: { status: "authenticated" },
      available_models: [],
      default_model_id: "gpt-6-luna",
      default_reasoning_effort: "medium",
      checked_at_ms: 1,
    };
    const { store } = await renderSidebar({ "provider.connections.list": () => ({ providers: [codex], checked_at_ms: 1 }) });
    await act(() => store.loadProviderConnections());
    const model = card("Refactor api").querySelector<HTMLElement>(".nx-sb-model")!;
    expect(model.textContent).toBe("GPT-6 Luna · Medium");
    expect(model.title).toBe("Codex · GPT-6 Luna（既定） · Medium（既定）");
    expect(card("Refactor api").querySelector("[data-model-brand]")?.getAttribute("data-model-brand")).toBe("openai");
    expect(card("Fix login").querySelector(".nx-sb-model")?.textContent).toBe("Claude Opus 4.6 · High");
  });

  it("ピアセッションやドライバー未取得時も整形済みドライバー名・モデル・Effort をツールチップへ出す", async () => {
    await renderSidebar(
      { "driver.list": () => ({ drivers: [] }) },
      {
        peerGroup: peerStatus({
          peer_sessions: [
            {
              peer_id: "peer-a",
              peer_name: "Desk PC",
              session: session("peer::peer-a::s9", "peer::peer-a::rw1", "Remote Codex", { driver_id: "acp:codex" }),
            },
          ],
        }),
      },
    );
    const peerCard = document.querySelector(".nx-sb-peer-session")!;
    expect(peerCard.querySelector<HTMLElement>(".nx-sb-model")?.title).toBe("Codex (ACP) · Codex (ACP)（既定） · Default");
  });

  it("同期済みピアセッションでは接続先プロバイダーの既定モデル・推論レベル・アイコンを解決して表示する", async () => {
    const remoteCodex: ProviderConnectionView = {
      provider_id: "acp:codex",
      driver_id: "acp:codex",
      kind: "plan_cli",
      auth_layer: "plan_cli",
      default_display_name: "Codex",
      display_name: "Codex",
      enabled: true,
      usable: true,
      installed: true,
      update_supported: false,
      usage_access_enabled: true,
      has_api_key: false,
      auth_status: { status: "authenticated" },
      available_models: [
        {
          model_id: "gpt-5.4",
          display_name: "GPT-5.4",
          provider_id: "acp:codex",
          driver_id: "acp:codex",
          supports_reasoning: true,
          context_window_tokens: 400_000,
          is_default: true,
          source: "live_probe",
        },
      ],
      default_model_id: "gpt-5.4",
      default_reasoning_effort: "high",
      checked_at_ms: 1,
    };
    const peer = peerStatus({
      peer_sessions: [
        {
          peer_id: "peer-a",
          peer_name: "Desk PC",
          session: session("peer::peer-a::s9", "peer::peer-a::rw1", "Remote Codex", { driver_id: "acp:codex" }),
        },
      ],
      peer_provider_connections: { "peer-a": [remoteCodex] },
    });
    await renderSidebar({ "peer_group.status": () => peer }, { peerGroup: peer });
    const peerCard = document.querySelector(".nx-sb-peer-session")!;
    const model = peerCard.querySelector<HTMLElement>(".nx-sb-model")!;
    expect(model.textContent).toBe("GPT-5.4 · High");
    expect(model.title).toContain("GPT-5.4（既定）");
    expect(model.title).toContain("High（既定）");
    expect(peerCard.querySelector("[data-model-brand]")?.getAttribute("data-model-brand")).toBe("openai");
  });

  it("行内のボタンやグリップからドラッグでき、他所の文字選択があっても並べ替える", async () => {
    const { sent } = await renderSidebar();
    vi.spyOn(window, "getSelection").mockReturnValue({ toString: () => "selected text" } as Selection);
    const dt = dataTransfer();
    const grip = groupHeader("beta-svc").querySelector(".nx-sb-drag-handle")!;
    expect(grip.getAttribute("title")).toBe("ドラッグして並び替え");
    placeRow(groupHeader("alpha-repo"), 0);
    fireEvent.dragStart(grip, { dataTransfer: dt });
    dragAt("drop", groupHeader("alpha-repo"), dt, 2);
    await vi.waitFor(() => expect(sent("workspace.reorder")).toEqual([{ workspace_ids: ["w2", "w1"] }]));

    placeRow(card("Fix login"), 300);
    const main = card("Refactor api").querySelector(".nx-sb-session-main")!;
    expect(main.getAttribute("draggable")).toBe("true");
    fireEvent.dragStart(main, { dataTransfer: dt });
    dragAt("drop", card("Fix login"), dt, 301);
    await vi.waitFor(() => expect(sent("session.reorder")).toEqual([{ scope: "workspace", workspace_id: "w1", session_ids: ["s2", "s1"] }]));
  });

  it("別 WS のセッションはワークスペース別では受け付けず、プロジェクト見出しの並べ替えは上下半分で挿入位置を決める", async () => {
    const { sent, store } = await renderSidebar({
      "project.reorder": (p: { project_ids: string[] }) => ({
        projects: p.project_ids.map((id, i) => ({ ...projects.find((x) => x.project_id === id)!, sort_order: i })),
      }),
    });
    const dt = dataTransfer();
    fireEvent.dragStart(card("Write docs"), { dataTransfer: dt });
    fireEvent.dragOver(card("Fix login"), { dataTransfer: dt });
    expect(card("Fix login").dataset.drop).toBeUndefined();
    fireEvent.drop(card("Fix login"), { dataTransfer: dt });
    expect(sent("session.reorder")).toEqual([]);

    fireEvent.click(screen.getByRole("button", { name: "プロジェクト別" }));
    expect(groupHeader("プロジェクトなし").querySelector(".nx-sb-drag-handle")).toBeNull();
    placeRow(groupHeader("Core Platform"), 0);
    fireEvent.dragStart(groupHeader("Docs"), { dataTransfer: dt });
    fireEvent.dragOver(groupHeader("プロジェクトなし"), { dataTransfer: dt });
    expect(groupHeader("プロジェクトなし").dataset.drop).toBeUndefined();
    dragAt("drop", groupHeader("Core Platform"), dt, 3);
    await vi.waitFor(() => expect(store.getState().projects.map((p) => p.project_id)).toEqual(["p2", "p1"]));
    expect(sent("project.reorder")).toEqual([{ project_ids: ["p2", "p1"] }]);
  });

  it("別プロジェクトのセッション行の前後や「プロジェクトなし」へ移し、移動先の位置で並び順を保存する", async () => {
    const { sent } = await renderSidebar();
    fireEvent.click(screen.getByRole("button", { name: "プロジェクト別" }));
    const dt = dataTransfer();
    placeRow(card("Write docs"), 50);
    fireEvent.dragStart(card("Refactor api"), { dataTransfer: dt });
    dragAt("dragOver", card("Write docs"), dt, 52);
    expect(card("Write docs").dataset.drop).toBe("before");
    dragAt("drop", card("Write docs"), dt, 52);
    await vi.waitFor(() => expect(sent("session.reorder")).toEqual([{ scope: "project", project_id: "p1", session_ids: ["s1", "s2", "s3"] }]));
    expect(sent("session.update")[0]).toEqual({
      session_id: "s2",
      update_project: true,
      project_id: "p1",
      update_model: false,
      update_reasoning_effort: false,
    });

    fireEvent.dragStart(card("Write docs"), { dataTransfer: dt });
    fireEvent.drop(groupHeader("プロジェクトなし"), { dataTransfer: dt });
    await vi.waitFor(() => expect(sent("session.reorder")).toHaveLength(2));
    expect(sent("session.update")[1]).toEqual({ session_id: "s3", update_project: true, update_model: false, update_reasoning_effort: false });
    expect(sent("session.reorder")[1]).toMatchObject({ scope: "project", session_ids: expect.arrayContaining(["s3"]) });
    expect(sent("session.reorder")[1]).not.toHaveProperty("project_id");
  });

  it("分割項目は選択中セッションがある時に同じ WS の別セッションを右クリックした場合だけ出す", async () => {
    const onOpenSplit = vi.fn();
    const menuOf = async (title: string) => {
      fireEvent.contextMenu(card(title), { clientX: 10, clientY: 20 });
      await screen.findByRole("menuitem", { name: "名前を変更" });
    };
    const closeMenu = () => fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" });

    await renderSidebar({}, { onOpenSplit, activeSessionId: "s1" });
    await menuOf("Refactor api");
    fireEvent.click(screen.getByRole("menuitem", { name: "右に分割して開く" }));
    expect(onOpenSplit).toHaveBeenCalledWith("w1", "s2", "right");
    fireEvent.click(within(card("Refactor api")).getByRole("button", { name: "Refactor api の操作" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: "下に分割して開く" }));
    expect(onOpenSplit).toHaveBeenLastCalledWith("w1", "s2", "down");

    await menuOf("Fix login");
    expect(screen.queryByRole("menuitem", { name: "右に分割して開く" })).toBeNull();
    expect(screen.queryByRole("menuitem", { name: "下に分割して開く" })).toBeNull();
    closeMenu();
    await menuOf("Write docs");
    expect(screen.queryByRole("menuitem", { name: "右に分割して開く" })).toBeNull();
    cleanup();

    await renderSidebar({}, { onOpenSplit });
    await menuOf("Refactor api");
    expect(screen.queryByRole("menuitem", { name: "右に分割して開く" })).toBeNull();
    cleanup();

    await renderSidebar({}, { activeSessionId: "s1" });
    await menuOf("Refactor api");
    expect(screen.queryByRole("menuitem", { name: "右に分割して開く" })).toBeNull();
  });

  it("選択中セッション行と別ペイン表示中の行を属性で区別し、未指定なら何も付けない", async () => {
    await renderSidebar({}, { activeSessionId: "s1", openSessionIds: ["s1", "s2"] });
    const selected = card("Fix login");
    expect(selected.dataset.selected).toBe("true");
    expect(selected.getAttribute("aria-current")).toBe("true");
    expect(selected.hasAttribute("data-split-open")).toBe(false);
    const split = card("Refactor api");
    expect(split.dataset.splitOpen).toBe("true");
    expect(split.hasAttribute("data-selected")).toBe(false);
    expect(within(split).getByRole("img", { name: "分割表示中" })).toBeTruthy();
    expect(card("Write docs").hasAttribute("data-split-open")).toBe(false);
    cleanup();

    await renderSidebar();
    expect(document.querySelector(".nx-sb-session[data-selected], .nx-sb-session[data-split-open], .nx-sb-session[aria-current]")).toBeNull();
  });

  it("ヘッダ・一覧スクロール・下部固定フッタの 3 層で、フッタにリモートツール単一ボタンとメッセージ検索を置く", async () => {
    const onOpenRemoteTool = vi.fn();
    const first = await renderSidebar({}, { onOpenRemoteTool });
    const root = document.querySelector<HTMLElement>(".sidebar.nx-sb")!;
    expect([...root.children].slice(0, 3).map((el) => el.className)).toEqual(["nx-sb-header", "nx-sb-scroll", "nx-sb-footer"]);
    const scroll = root.querySelector<HTMLElement>(".nx-sb-scroll")!;
    const footer = root.querySelector<HTMLElement>(".nx-sb-footer")!;
    expect(scroll.querySelector(".nx-sb-groups")).toBeTruthy();
    expect(within(footer).getByRole("searchbox", { name: "全セッションのメッセージを検索" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "SFTP" })).toBeNull();
    expect(screen.queryByRole("button", { name: "DB Inspector" })).toBeNull();

    fireEvent.click(within(footer).getByRole("button", { name: "リモートツール" }));
    expect(onOpenRemoteTool).toHaveBeenCalledWith("leases");
    expect(first.onOpen).not.toHaveBeenCalled();
    cleanup();

    const { onOpen } = await renderSidebar();
    fireEvent.click(screen.getByRole("button", { name: "リモートツール" }));
    expect(onOpen).toHaveBeenCalledWith("w1", { kind: "lease-monitor" });
    cleanup();

    const fake = fakeRpc({ "workspace.list": () => ({ workspaces: [] }), "session.list": () => ({ sessions: [] }) });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(1));
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    render(
      <CoreProvider value={{ store, connection: {} as DaemonConnection }}>
        <Sidebar onOpen={vi.fn()} onOpenRemoteTool={onOpenRemoteTool} />
      </CoreProvider>,
    );
    await screen.findByText("ワークスペースが登録されていません。");
    expect((screen.getByRole("button", { name: "リモートツール" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("メッセージ検索と一覧操作の失敗は内部値を出さずに表示する", async () => {
    await renderSidebar({
      "session.search": () => {
        throw new Error("internal_error: SQLITE_BUSY at /home/dev/nexum.db");
      },
      "session.set_completed": () => {
        throw new Error("unknown variant `done`, expected one of `a`");
      },
    });
    const box = screen.getByRole("searchbox", { name: "全セッションのメッセージを検索" });
    fireEvent.change(box, { target: { value: "token" } });
    fireEvent.submit(box.closest("form")!);
    const generic = "処理に失敗しました。しばらく待ってから再度お試しください。";
    expect((await screen.findByRole("alert")).textContent).toBe(generic);

    fireEvent.contextMenu(card("Refactor api"), { clientX: 10, clientY: 20 });
    fireEvent.click(await screen.findByRole("menuitem", { name: "完了済みに移動" }));
    await vi.waitFor(() => expect(screen.getAllByRole("alert")).toHaveLength(2));
    expect(screen.getAllByRole("alert").map((el) => el.textContent)).toEqual([generic, generic]);
  });

  it("メッセージ検索は入力を空にした瞬間・× ボタン・Escape で結果を即時に消す", async () => {
    const hit = { session_id: "s1", workspace_id: "w1", session_title: "Fix login", turn_id: "t1", role: "user", snippet: "token expired", seq_id: 3, created_at_ms: 1 };
    const { sent } = await renderSidebar({ "session.search": () => ({ hits: [hit] }) });
    const box = screen.getByRole("searchbox", { name: "全セッションのメッセージを検索" });
    const runSearch = async () => {
      fireEvent.change(box, { target: { value: "token" } });
      fireEvent.submit(box.closest("form")!);
      expect(await screen.findByText("token expired")).toBeTruthy();
    };
    expect(screen.queryByRole("button", { name: "検索をクリア" })).toBeNull();

    await runSearch();
    fireEvent.change(box, { target: { value: "" } });
    expect(screen.queryByText("token expired")).toBeNull();
    expect(screen.queryByText("一致するメッセージはありません。")).toBeNull();

    await runSearch();
    fireEvent.click(screen.getByRole("button", { name: "検索をクリア" }));
    expect(screen.queryByText("token expired")).toBeNull();
    expect((box as HTMLInputElement).value).toBe("");
    expect(document.activeElement).toBe(box);

    await runSearch();
    fireEvent.keyDown(box, { key: "Escape", isComposing: true });
    expect(screen.getByText("token expired")).toBeTruthy();
    fireEvent.keyDown(box, { key: "Escape" });
    expect(screen.queryByText("token expired")).toBeNull();
    expect(sent("session.search")).toEqual([
      { query: "token", limit: 50 },
      { query: "token", limit: 50 },
      { query: "token", limit: 50 },
    ]);
  });
});

const member = (peerId: string, name: string, extra: Partial<PeerMemberSummary> = {}): PeerMemberSummary => ({
  peer_id: peerId,
  display_name: name,
  role: "member",
  is_self: false,
  status: "online",
  workspace_count: 1,
  session_count: 0,
  drivers: [],
  ...extra,
});

const peerSessions = [
  session("ps1", "rw1", "Remote build", { status: "running", last_turn_started_at_ms: NOW - 10_000 }),
  session("ps2", "rw1", "Remote review", { sort_order: 1, last_output_at_ms: NOW - 2 * MIN }),
  session("ps3", "rw1", "Remote done", { completed_at_ms: NOW - 1 }),
];

const peerStatus = (extra: Partial<PeerGroupStatusResult> = {}): PeerGroupStatusResult => ({
  local_peer: { peer_id: "self", display_name: "Main PC", detected_lan_urls: [], lan_listener_active: true },
  group: {
    group_id: "g1",
    name: "Home Lab",
    role: "owner",
    coordinator_url: "http://192.0.2.10:48200",
    candidate_urls: [],
    lan_enabled: true,
    created_at_ms: 1,
    updated_at_ms: 1,
  },
  members: [
    member("self", "Main PC", { is_self: true, role: "owner" }),
    member("peer-a", "Desk PC"),
    member("peer-b", "Laptop", { status: "offline" }),
    member("peer-c", "Old PC", { status: "revoked" }),
  ],
  peer_workspaces: [{ peer_id: "peer-a", peer_name: "Desk PC", workspace: ws("rw1", "remote-repo", 0) }],
  peer_sessions: peerSessions.map((s) => ({ peer_id: "peer-a", peer_name: "Desk PC", session: s })),
  peer_attentions: [],
  ...extra,
});

const peerSection = () => document.querySelector<HTMLElement>(".nx-sb-peer-group");
const peerMember = (name: string) => screen.getByText(name, { selector: ".nx-sb-group-name" }).closest(".nx-sb-peer-member")! as HTMLElement;
const peerTitles = () => [...document.querySelectorAll(".nx-sb-peer-session .nx-sb-session-title-text")].map((el) => el.textContent);

describe("Sidebar PC グループ", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "Date"] });
    vi.setSystemTime(NOW);
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("peerGroup が未指定・null・グループ未参加なら専用セクションを出さない", async () => {
    await renderSidebar();
    expect(peerSection()).toBeNull();
    cleanup();
    await renderSidebar({}, { peerGroup: null });
    expect(peerSection()).toBeNull();
    cleanup();
    await renderSidebar({}, { peerGroup: peerStatus({ group: undefined }) });
    expect(peerSection()).toBeNull();
  });

  it("ローカルのワークスペースと分けて、オンライン数・接続先 PC・状態・セッション数を表示する", async () => {
    await renderSidebar({}, { peerGroup: peerStatus() });
    const section = peerSection()!;
    expect(section.getAttribute("aria-label")).toBe("Home Lab");
    expect(section.closest(".nx-sb-groups")).toBeNull();
    expect(within(section).queryByText("alpha-repo")).toBeNull();
    expect(within(section).getByText("1/2 オンライン")).toBeTruthy();
    expect([...section.querySelectorAll(".nx-sb-peer-member .nx-sb-group-name")].map((el) => el.textContent)).toEqual(["Desk PC", "Laptop"]);

    const desk = peerMember("Desk PC");
    expect(desk.querySelector(".nx-sb-peer-dot")?.getAttribute("data-status")).toBe("online");
    expect(desk.querySelector(".nx-sb-peer-pill")).toBeNull();
    expect(desk.querySelector(".nx-sb-count")?.textContent).toBe("2");
    expect(within(desk).getAllByText("remote-repo")).toHaveLength(2);
    const laptop = peerMember("Laptop");
    expect(within(laptop).getByText("オフライン", { selector: ".nx-sb-peer-pill" })).toBeTruthy();
    expect(within(laptop).getByText("セッションなし")).toBeTruthy();

    expect(peerTitles()).toEqual(["Remote build", "Remote review"]);
    expect(titles()).toContain("Fix login");
    expect(screen.getByRole("tab", { name: /進行中/ }).textContent).toBe("進行中 (5)");
  });

  it("viewer ロールおよび client_only メンバーはサイドバーの接続先 PC 一覧から除外する", async () => {
    await renderSidebar(
      {},
      {
        peerGroup: peerStatus({
          members: [
            member("self", "Main PC", { is_self: true, role: "owner" }),
            member("peer-a", "Desk PC"),
            member("peer-viewer", "Pocket Viewer", { role: "viewer", client_only: true }),
            member("peer-mobile", "Mobile Control", { role: "member", client_only: true }),
          ],
        }),
      },
    );
    const section = peerSection()!;
    expect([...section.querySelectorAll(".nx-sb-peer-member .nx-sb-group-name")].map((el) => el.textContent)).toEqual(["Desk PC"]);
    expect(within(section).queryByText("Pocket Viewer")).toBeNull();
    expect(within(section).queryByText("Mobile Control")).toBeNull();
  });

  it("検索語と進行中／完了済みタブで接続先 PC のセッションも絞り込む", async () => {
    await renderSidebar({}, { peerGroup: peerStatus() });
    fireEvent.change(search(), { target: { value: "review" } });
    expect(peerTitles()).toEqual(["Remote review"]);
    fireEvent.change(search(), { target: { value: "remote-repo build" } });
    expect(peerTitles()).toEqual(["Remote build"]);
    fireEvent.change(search(), { target: { value: "" } });
    fireEvent.click(screen.getByRole("tab", { name: /完了済み/ }));
    expect(peerTitles()).toEqual(["Remote done"]);
  });

  it("選択中・分割表示中を強調し、クリックで接続先のセッションを開く", async () => {
    const { onOpen } = await renderSidebar({}, { peerGroup: peerStatus(), activeSessionId: "ps2", openSessionIds: ["ps1", "ps2"] });
    expect(card("Remote review").getAttribute("data-selected")).toBe("true");
    expect(card("Remote build").getAttribute("data-split-open")).toBe("true");
    fireEvent.click(screen.getByText("Remote build"));
    expect(onOpen).toHaveBeenCalledWith("rw1", { kind: "session", sessionId: "ps1" });
  });

  it("セクションと接続先 PC を折りたたみ、状態を localStorage に保存する", async () => {
    await renderSidebar({}, { peerGroup: peerStatus() });
    const section = peerSection()!;
    fireEvent.click(within(peerMember("Desk PC")).getByRole("button", { name: "折りたたむ" }));
    expect(collapsedText("Remote build")).toBe(true);
    fireEvent.click(within(section.querySelector(".nx-sb-peer-section-header")! as HTMLElement).getByRole("button", { name: "折りたたむ" }));
    expect(document.getElementById("nx-sb-peer-body")?.getAttribute("aria-hidden")).toBe("true");
    expect(JSON.parse(localStorage.getItem("nexum.sidebar.peerCollapsed")!)).toEqual({ section: true, peers: ["peer-a"] });

    cleanup();
    await renderSidebar({}, { peerGroup: peerStatus() });
    expect(document.getElementById("nx-sb-peer-body")?.getAttribute("aria-hidden")).toBe("true");
    fireEvent.change(search(), { target: { value: "remote" } });
    expect(document.getElementById("nx-sb-peer-body")?.getAttribute("aria-hidden")).toBe("false");
    expect(collapsedText("Remote build")).toBe(false);
  });

  it("新規セッションはオンラインの PC だけ要求でき、管理ボタンで PC グループ設定を開く", async () => {
    const onNewPeerSession = vi.fn();
    const onManagePeerGroup = vi.fn();
    await renderSidebar({}, { peerGroup: peerStatus(), onNewPeerSession, onManagePeerGroup });
    const laptopNew = within(peerMember("Laptop")).getByRole("button", { name: "この PC で新規セッション" }) as HTMLButtonElement;
    expect(laptopNew.disabled).toBe(true);
    fireEvent.click(within(peerMember("Desk PC")).getByRole("button", { name: "この PC で新規セッション" }));
    expect(onNewPeerSession).toHaveBeenCalledWith("peer-a");
    fireEvent.click(within(peerSection()!).getByRole("button", { name: "PC グループを管理" }));
    expect(onManagePeerGroup).toHaveBeenCalledTimes(1);
  });

  it("接続先 PC が無いグループは空表示と管理ボタンを出す", async () => {
    const onManagePeerGroup = vi.fn();
    await renderSidebar({}, { peerGroup: peerStatus({ members: [member("self", "Main PC", { is_self: true })], peer_sessions: [] }), onManagePeerGroup });
    const section = peerSection()!;
    expect(within(section).getByText("接続済みの PC はありません")).toBeTruthy();
    expect(within(section).queryByText(/オンライン$/)).toBeNull();
    const manage = within(section).getAllByRole("button", { name: "PC グループを管理" });
    expect(manage).toHaveLength(2);
    fireEvent.click(manage[1]);
    expect(onManagePeerGroup).toHaveBeenCalledTimes(1);
  });

  it("接続先セッションのメニューは分割・完了・停止を出し、プロジェクト移動と並べ替えを出さない", async () => {
    const onOpenSplit = vi.fn();
    const { sent } = await renderSidebar(
      {
        "session.set_completed": (p: { session_id: string }) => ({
          session: { ...peerSessions.find((s) => s.session_id === p.session_id)!, completed_at_ms: NOW },
        }),
        "session.stop": () => ({ stopped: true }),
      },
      { peerGroup: peerStatus(), onOpenSplit, activeSessionId: "s1" },
    );
    expect(card("Remote review").getAttribute("draggable")).toBeNull();
    fireEvent.contextMenu(card("Remote review"));
    expect(await screen.findByRole("menuitem", { name: "下に分割して開く" })).toBeTruthy();
    expect(screen.queryByRole("menuitem", { name: "プロジェクトへ移動" })).toBeNull();
    expect(screen.queryByRole("menuitem", { name: "上へ移動" })).toBeNull();
    expect(screen.queryByRole("menuitem", { name: "実行停止" })).toBeNull();
    fireEvent.click(screen.getByRole("menuitem", { name: "右に分割して開く" }));
    expect(onOpenSplit).toHaveBeenCalledWith("rw1", "ps2", "right");

    fireEvent.contextMenu(card("Remote review"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "完了済みに移動" }));
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    expect(sent("session.set_completed")).toEqual([{ session_id: "ps2", completed: true }]);

    fireEvent.contextMenu(card("Remote build"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "実行停止" }));
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    expect(sent("session.stop")).toHaveLength(1);
  });
  it("失効済みと自分自身の peer_sessions はサイドバー表示・件数・稼働判定から除外する", async () => {
    const extra = [
      { peer_id: "peer-c", peer_name: "Old PC", session: session("rc1", "rw9", "Revoked run", { status: "running" }) },
      { peer_id: "peer-c", peer_name: "Old PC", session: session("rc2", "rw9", "Revoked done", { completed_at_ms: NOW - 1 }) },
      { peer_id: "self", peer_name: "Main PC", session: session("self1", "rw8", "Self echo") },
    ];
    const base = peerStatus();
    await renderSidebar({}, { peerGroup: { ...base, peer_sessions: [...base.peer_sessions, ...extra] } });
    expect(screen.queryByText("Revoked run")).toBeNull();
    expect(screen.queryByText("Self echo")).toBeNull();
    expect(screen.getByRole("tab", { name: /進行中/ }).textContent).toBe("進行中 (5)");
    expect(screen.getByRole("tab", { name: /完了済み/ }).textContent).toBe("完了済み (2)");
    fireEvent.click(screen.getByRole("tab", { name: /完了済み/ }));
    expect(peerTitles()).toEqual(["Remote done"]);
  });

  it("接続先セッションのインライン名前変更は session.update で確定する", async () => {
    const { sent } = await renderSidebar(
      { "session.update": (p: { session_id: string; title?: string }) => ({ ...peerSessions[1], title: p.title }) },
      { peerGroup: peerStatus() },
    );
    fireEvent.contextMenu(card("Remote review"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "名前を変更" }));
    const input = screen.getByRole("textbox", { name: "名前を変更" });
    fireEvent.change(input, { target: { value: "Remote review 2" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    expect(sent("session.update")).toEqual([
      { session_id: "ps2", title: "Remote review 2", update_project: false, update_model: false, update_reasoning_effort: false },
    ]);
  });

  it("接続先の Scratch ワークスペースは「ワークスペースなし」と表示し、root_path を出さない", async () => {
    const scratch = ws("rw2", "nexum-scratch-9z", 1, { root_path: "/tmp/nexum-scratch-9z", is_git_repo: false, is_scratch: true });
    const base = peerStatus();
    await renderSidebar(
      {},
      {
        peerGroup: {
          ...base,
          peer_workspaces: [...base.peer_workspaces, { peer_id: "peer-a", peer_name: "Desk PC", workspace: scratch }],
          peer_sessions: [{ peer_id: "peer-a", peer_name: "Desk PC", session: session("ps9", "rw2", "Remote scratch") }],
        },
      },
    );
    expect(within(card("Remote scratch")).getByText("ワークスペースなし")).toBeTruthy();
    expect(document.body.textContent).not.toContain("nexum-scratch-9z");
    expect(document.querySelector('[title="/tmp/nexum-scratch-9z"]')).toBeNull();
  });

  it("検索が接続先セッションだけに一致すると「一致なし」を出さず、ローカルだけに一致すると空の接続先を隠す", async () => {
    await renderSidebar({}, { peerGroup: peerStatus() });
    fireEvent.change(search(), { target: { value: "Remote review" } });
    expect(peerTitles()).toEqual(["Remote review"]);
    expect(screen.queryByText("一致するセッションはありません。")).toBeNull();
    expect([...peerSection()!.querySelectorAll(".nx-sb-peer-member .nx-sb-group-name")].map((el) => el.textContent)).toEqual(["Desk PC"]);

    fireEvent.change(search(), { target: { value: "Fix login" } });
    expect(titles()).toEqual(["Fix login"]);
    expect(peerSection()).toBeNull();

    fireEvent.change(search(), { target: { value: "zzz-nothing" } });
    expect(screen.getByText("一致するセッションはありません。")).toBeTruthy();
  });

  it("未処理の質問・承認待ちがある実行中セッションは「作業中」ではなく「回答待ち」と要対応ドットを表示し、解決後は作業中へ戻す", async () => {
    const { store } = await renderSidebar({
      "attention.list": () => ({
        items: [
          {
            attention_id: "att_q1",
            workspace_id: "w1",
            session_id: "s1",
            kind: "clarification_question",
            status: "pending",
            title: "続行しますか？",
            options: [],
            blocked_downstream_count: 0,
            created_at_ms: NOW,
          },
        ],
      }),
    });

    const fix = card("Fix login");
    expect(within(fix).getByText("回答待ち")).toBeTruthy();
    expect(within(fix).queryByText(/^作業中 /)).toBeNull();
    expect(fix.querySelector(".tone-dot")?.getAttribute("data-tone")).toBe("attention");

    act(() => {
      store.onEnvelope({
        seq_id: 2,
        timestamp_ms: NOW + 1000,
        event: {
          type: "attention_updated",
          item: {
            attention_id: "att_q1",
            workspace_id: "w1",
            session_id: "s1",
            kind: "clarification_question",
            status: "resolved",
            title: "続行しますか？",
            options: [],
            blocked_downstream_count: 0,
            created_at_ms: NOW,
            resolved_at_ms: NOW + 1000,
          },
        },
      });
    });

    expect(within(fix).queryByText("回答待ち")).toBeNull();
    expect(within(fix).getByText(/^作業中 /)).toBeTruthy();
    expect(fix.querySelector(".tone-dot")?.getAttribute("data-tone")).toBe("running");

    // 非ブロッキングの agent_task では回答待ちに切り替えず作業中を維持する
    act(() => {
      store.onEnvelope({
        seq_id: 3,
        timestamp_ms: NOW + 2000,
        event: {
          type: "attention_created",
          item: {
            attention_id: "att_nb",
            workspace_id: "w1",
            session_id: "s1",
            kind: "agent_task",
            status: "pending",
            title: "進捗確認タスク",
            payload_json: JSON.stringify({ non_blocking: true }),
            options: [],
            blocked_downstream_count: 0,
            created_at_ms: NOW + 2000,
          },
        },
      });
    });
    expect(within(fix).queryByText("回答待ち")).toBeNull();
    expect(within(fix).getByText(/^作業中 /)).toBeTruthy();
  });

  it("ランタイム再起動メニュー: idle/stopped/error は即時実行、running は確認後実行、import:* は非表示、peer でも実行可能", async () => {
    const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(true);
    const extraSessions: SessionSummary[] = [
      ...sessions,
      session("s-err", "w1", "Broken session", { status: "error", sort_order: 2 }),
      session("s-stop", "w1", "Stopped session", { status: "stopped", sort_order: 3 }),
      session("s-imp", "w1", "Imported session", { driver_id: "import:claude", sort_order: 4 }),
    ];
    const { sent } = await renderSidebar(
      { "session.list": () => ({ sessions: extraSessions }) },
      { peerGroup: peerStatus() },
    );

    // 1. idle (Refactor api) は確認ダイアログなしで即時実行
    fireEvent.contextMenu(card("Refactor api"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "ランタイムを再起動" }));
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    expect(confirmSpy).not.toHaveBeenCalled();
    expect(sent("session.restart")).toEqual([{ session_id: "s2" }]);

    // 2. error / stopped も確認ダイアログなしで即時実行
    fireEvent.contextMenu(card("Broken session"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "ランタイムを再起動" }));
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    fireEvent.contextMenu(card("Stopped session"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "ランタイムを再起動" }));
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    expect(confirmSpy).not.toHaveBeenCalled();
    expect(sent("session.restart")).toEqual([{ session_id: "s2" }, { session_id: "s-err" }, { session_id: "s-stop" }]);

    // 3. running (Fix login) は確認ダイアログを表示し、キャンセル時は RPC を送らない
    confirmSpy.mockReturnValueOnce(false);
    fireEvent.contextMenu(card("Fix login"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "ランタイムを再起動" }));
    expect(confirmSpy).toHaveBeenCalledTimes(1);
    expect(sent("session.restart")).toHaveLength(3);

    // OK なら RPC 送信
    confirmSpy.mockReturnValueOnce(true);
    fireEvent.contextMenu(card("Fix login"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "ランタイムを再起動" }));
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    expect(sent("session.restart")).toHaveLength(4);
    expect(sent("session.restart")[3]).toEqual({ session_id: "s1" });

    // 4. import:* セッションにはメニュー項目を出さない
    fireEvent.contextMenu(card("Imported session"));
    await screen.findByRole("menuitem", { name: "開く" });
    expect(screen.queryByRole("menuitem", { name: "ランタイムを再起動" })).toBeNull();

    // 5. Peer セッション (Remote review: idle) からも再起動できる
    fireEvent.contextMenu(card("Remote review"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "ランタイムを再起動" }));
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    expect(sent("session.restart")[4]).toEqual({ session_id: "ps2" });
  });

  it("ランタイム再起動中は二重クリックを防止し、失敗時は FormError に表示する", async () => {
    let rejectRestart!: (err: Error) => void;
    const { sent } = await renderSidebar({
      "session.restart": () =>
        new Promise((_, reject) => {
          rejectRestart = reject;
        }),
    });

    fireEvent.contextMenu(card("Refactor api"));
    fireEvent.click(await screen.findByRole("menuitem", { name: "ランタイムを再起動" }));
    expect(sent("session.restart")).toEqual([{ session_id: "s2" }]);

    // 再起動中に再度メニューを開くと「再起動中…」かつ disabled
    fireEvent.contextMenu(card("Refactor api"));
    const item = await screen.findByRole("menuitem", { name: "再起動中…" });
    expect((item as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(item);
    expect(sent("session.restart")).toHaveLength(1);

    // 失敗すると FormError (role="alert") に表示され、再操作可能に戻る
    await act(async () => {
      rejectRestart(new Error("MCP server failed to start"));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(screen.getByRole("alert").textContent).toContain("MCP server failed to start");

    fireEvent.contextMenu(card("Refactor api"));
    const retryItem = await screen.findByRole("menuitem", { name: "ランタイムを再起動" });
    expect((retryItem as HTMLButtonElement).disabled).toBe(false);
  });

  it("他セッションの text_delta と 1 秒経過で Sidebar 本体を再レンダーせず、lease-wait 変化時のみ更新する", async () => {
    const fake = fakeRpc({
      "session.events": () => ({ events: [], has_more: false }),
    });
    const store = new CoreStore(fake.rpc);
    store.onEnvelope(connected(1));
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    await act(async () => {
      await store.ensureSessionEvents("s1");
      await store.ensureSessionEvents("s2");
    });

    const onRender = vi.fn();
    render(
      <CoreProvider value={{ store, connection: { callRpc: fake.rpc } as unknown as DaemonConnection }}>
        <Profiler id="sidebar" onRender={onRender}>
          <Sidebar onOpen={vi.fn()} />
        </Profiler>
      </CoreProvider>,
    );
    await screen.findByText("develop");
    expect(within(card("Fix login")).getByText("作業中 01:23")).toBeTruthy();

    // 初期描画後のカウントをリセット
    onRender.mockClear();

    // 他セッションの text_delta は sessionTurns を更新するが Sidebar 本体は再レンダーしない
    const turnsBefore = store.getState().sessionTurns;
    act(() => {
      store.onEnvelope({
        seq_id: 2,
        timestamp_ms: NOW + 100,
        event: {
          type: "agent_event",
          session_id: "s2",
          event: { kind: "text_delta", turn_id: "t1", delta: "streaming..." },
        },
      });
    });
    expect(store.getState().sessionTurns).not.toBe(turnsBefore);
    expect(onRender).not.toHaveBeenCalled();

    // 1 秒経過で稼働中セッションの時計は更新されるが、Sidebar 本体の再レンダーは起きない
    const getStateSpy = vi.spyOn(store, "getState");
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(within(card("Fix login")).getByText("作業中 01:24")).toBeTruthy();
    expect(getStateSpy).not.toHaveBeenCalled();
    getStateSpy.mockRestore();

    // 実行中セッションが lease_required を受けると lease-wait 表示へ更新される
    act(() => {
      store.onEnvelope({
        seq_id: 3,
        timestamp_ms: NOW + 1100,
        event: {
          type: "agent_event",
          session_id: "s1",
          event: { kind: "turn_started", turn_id: "t-lease" },
        },
      });
    });
    onRender.mockClear();
    act(() => {
      store.onEnvelope({
        seq_id: 4,
        timestamp_ms: NOW + 1200,
        event: {
          type: "agent_event",
          session_id: "s1",
          event: { kind: "lease_required", turn_id: "t-lease", target_id: "srv-1", os_user: "deploy", scope: "exec" },
        },
      });
    });
    expect(onRender).toHaveBeenCalled();
    expect(within(card("Fix login")).getByText("リース待ち")).toBeTruthy();

    // turn_finished で lease-wait が解除される
    act(() => {
      store.onEnvelope({
        seq_id: 5,
        timestamp_ms: NOW + 1300,
        event: {
          type: "agent_event",
          session_id: "s1",
          event: { kind: "turn_finished", turn_id: "t-lease", stop_reason: "completed" },
        },
      });
    });
    expect(within(card("Fix login")).queryByText("リース待ち")).toBeNull();
  });
});
