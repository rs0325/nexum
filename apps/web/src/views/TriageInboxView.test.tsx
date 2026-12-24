import type { AttentionItem, PeerGroupStatusResult, SessionSummary } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import brand from "virtual:nexum-brand";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import "../i18n";
import { resetAllKeybinds, setKeybind } from "../keybindings/keybindStore";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import TriageInboxView from "./TriageInboxView";

function attention(id: string, overrides: Partial<AttentionItem> = {}): AttentionItem {
  return {
    attention_id: id,
    workspace_id: "w1",
    session_id: "s1",
    kind: "tool_approval",
    status: "pending",
    title: `item ${id}`,
    options: [],
    blocked_downstream_count: 0,
    created_at_ms: Date.now(),
    ...overrides,
  };
}

const workspace = (id: string, name: string) => ({
  workspace_id: id,
  name,
  root_path: `/${id}`,
  is_git_repo: false,
  created_at_ms: 1,
  updated_at_ms: 1,
});

async function setup(
  items: AttentionItem[],
  {
    workspaces = [workspace("w1", "repo")],
    sessions = [],
    hold,
    failIds = [],
    peerStatus,
    onOpenSession,
  }: {
    workspaces?: ReturnType<typeof workspace>[];
    sessions?: SessionSummary[];
    hold?: Promise<void>;
    failIds?: string[];
    peerStatus?: PeerGroupStatusResult;
    onOpenSession?: (workspaceId: string, sessionId: string) => void;
  } = {},
) {
  const resolved: { attention_id: string; decision: unknown }[] = [];
  const rpc = (async (method: string, params?: unknown) => {
    switch (method) {
      case "fs.preview_image":
        return { mime_type: "video/webm", data_base64: "AQ==", byte_length: 1 };
      case "workspace.list":
        return { workspaces };
      case "driver.list":
        return { drivers: [] };
      case "session.list":
        return { sessions };
      case "session.events":
        return { events: [], has_more: false };
      case "pty.list":
        return { ptys: [] };
      case "attention.list":
        return { items };
      case "peer_group.status":
        if (!peerStatus) throw new Error("method not found");
        return peerStatus;
      case "attention.resolve": {
        const request = params as { attention_id: string; decision: unknown };
        resolved.push(request);
        await hold;
        if (failIds.includes(request.attention_id)) throw new Error("denied");
        const item = items.find((i) => i.attention_id === request.attention_id)!;
        return { item: { ...item, status: "resolved" } };
      }
      default:
        throw new Error(`unexpected rpc ${method}`);
    }
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "0.3", current_seq_id: 1 } });
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  const view = render(
    <CoreProvider value={{ store, connection: { callRpc: rpc } as DaemonConnection }}>
      <TriageInboxView onOpenSession={onOpenSession} />
    </CoreProvider>,
  );
  await waitFor(() => {
    expect(view.container.querySelector(".inbox-detail-pane > article, .inbox-detail-pane > .panel-placeholder")).toBeTruthy();
  });
  return { store, resolved, view };
}

const titles = () => screen.getAllByRole("button", { name: /^item / }).map((b) => b.querySelector(".inbox-item-title")!.textContent);
const detail = () => screen.getByRole("article");

async function press(key: string, target: Element | Window = window, init: KeyboardEventInit = {}) {
  await act(async () => {
    fireEvent.keyDown(target, { key, ...init });
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

const LIST_COLLAPSED_KEY = `${brand.cliName}.inboxListCollapsed.v1`;
const inbox = () => document.querySelector(".inbox")!;
const listPane = () => document.querySelector<HTMLElement>(".inbox-list-pane")!;
const expandButton = () => document.querySelector<HTMLButtonElement>(".inbox-detail-pane > .inbox-expand-list-btn");

describe("TriageInboxView", () => {
  it("受信箱の説明内の動画をプレビューする", async () => {
    const { resolved } = await setup([attention("media", { description: "![動画](./demo.webm)" })]);
    await waitFor(() => expect(detail().querySelector("video:not([controls])")?.getAttribute("src")).toMatch(/^blob:/));
    const pause = vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => {});
    fireEvent.click(detail().querySelector(".rm-media-thumb")!);
    expect(screen.getByRole("dialog").querySelector("video[controls]")).toBeTruthy();
    await press("y");
    await press("n");
    expect(resolved).toEqual([]);
    await press("Escape");
    pause.mockRestore();
    await press("y");
    expect(resolved).toHaveLength(1);
  });

  it("選択肢内の画像の拡大・背景クリック・数字キーで回答しない", async () => {
    const { resolved } = await setup([attention("choice", {
      kind: "clarification_question",
      options: [{ option_id: "a", label: "候補", description: "![図](https://example.org/a.png)", tone: "neutral" }],
    })]);
    const image = await within(detail()).findByAltText("図");
    expect(image.closest("button.attention-button")).toBeTruthy();
    fireEvent.click(image);
    await press("1");
    fireEvent.click(screen.getByRole("dialog"));
    expect(resolved).toEqual([]);
  });

  it("詳細の段落、番号付きリスト、強調、コードと改行を保持する", async () => {
    const description = "手順です。\n順番に確認します。\n\n1. **準備**\n   続き\n2. `pnpm dev`\n\n確認できますか？";
    await setup([attention("steps", { description })]);
    const body = detail().querySelector(".inbox-rich-description")!;
    expect(body.querySelectorAll("p")).toHaveLength(2);
    expect(body.querySelector("p br")).toBeTruthy();
    expect(body.querySelectorAll("ol > li")).toHaveLength(2);
    expect(body.querySelector("li strong")?.textContent).toBe("準備");
    expect(body.querySelector("li br")).toBeTruthy();
    expect(body.querySelector("li code")?.textContent).toBe("pnpm dev");
  });

  afterEach(() => {
    cleanup();
    resetAllKeybinds();
    localStorage.removeItem(LIST_COLLAPSED_KEY);
  });

  it("優先度順に並べ、解決後は次の最優先 Pending へ自動で移る", async () => {
    const { resolved } = await setup([
      attention("old", { created_at_ms: Date.now() - 3 * 60_000 }),
      attention("blocker", { blocked_downstream_count: 4 }),
      attention("done", { status: "resolved" }),
    ]);
    expect(titles()).toEqual(["item blocker", "item old"]);
    expect(within(detail()).getByRole("heading").textContent).toBe("item blocker");
    expect(screen.getByText("後続 4")).toBeTruthy();
    expect(screen.getAllByText("3 分前").length).toBeGreaterThan(0);

    await press("y");
    expect(resolved).toEqual([{ attention_id: "blocker", decision: { kind: "approve" } }]);
    expect(titles()).toEqual(["item old"]);
    expect(within(detail()).getByRole("heading").textContent).toBe("item old");

    fireEvent.click(screen.getByRole("button", { name: "すべて" }));
    expect(titles()).toHaveLength(3);
  });

  it("同じ質問の再描画では回答を保ち、選択肢が短縮されたら初期化する", async () => {
    const question = attention("q", {
      kind: "clarification_question",
      payload_json: JSON.stringify({ is_multi_select: true, question: "色は？" }),
      options: [
        { option_id: "a", label: "赤", description: " 赤 ", tone: "neutral" },
        { option_id: "b", label: "青", tone: "neutral" },
      ],
    });
    const { store, resolved } = await setup([question]);
    const update = (seq: number, options: AttentionItem["options"]) =>
      act(() => store.onEnvelope({
        seq_id: seq, timestamp_ms: seq,
        event: { type: "attention_updated", item: { ...question, options } },
      }));
    const form = within(detail());
    expect(form.getAllByText("赤")).toHaveLength(1);
    fireEvent.click(form.getAllByRole("checkbox")[1]);
    fireEvent.change(form.getByRole("textbox"), { target: { value: "緑" } });
    update(2, [...question.options]);
    expect(form.getByRole("checkbox", { checked: true })).toBeTruthy();
    update(3, question.options.slice(0, 1));
    expect(form.getAllByRole("checkbox")).toHaveLength(1);
    expect(form.queryByRole("checkbox", { checked: true })).toBeNull();
    expect((form.getByRole("textbox") as HTMLInputElement).value).toBe("");
    expect((form.getByRole("button", { name: "回答を送信" }) as HTMLButtonElement).disabled).toBe(true);
    expect(resolved).toEqual([]);
  });

  it("確認済み単独のタスクは3行、選択肢付きの質問は1行で自由入力する", async () => {
    await setup([
      attention("task", {
        kind: "agent_task", blocked_downstream_count: 2,
        options: [{ option_id: "acknowledge", label: "Acknowledge", tone: "approve_once" }],
      }),
      attention("q", {
        kind: "clarification_question",
        options: [{ option_id: "a", label: "赤", tone: "neutral" }],
      }),
    ]);
    const rows = () => (within(detail()).getByRole("textbox") as HTMLTextAreaElement).rows;
    expect(rows()).toBe(3);
    fireEvent.click(screen.getByRole("button", { name: /^item q/ }));
    expect(rows()).toBe(1);
  });

  it("複数選択の改行境界を守り、数字キーでは確定しない", async () => {
    const { resolved } = await setup([attention("q", {
      kind: "clarification_question",
      payload_json: JSON.stringify({ is_multi_select: true, question: "色は？" }),
      options: [{ option_id: "a", label: "青\n緑", tone: "neutral" }],
    })]);
    await press("1");
    expect(resolved).toEqual([]);
    fireEvent.click(within(detail()).getByRole("checkbox"));
    fireEvent.paste(within(detail()).getByRole("textbox"), { clipboardData: { getData: () => "赤\r\n白" } });
    fireEvent.click(within(detail()).getByRole("button", { name: "回答を送信" }));
    await waitFor(() => expect(resolved).toEqual([{ attention_id: "q", decision: { kind: "text_response", text: "青 緑\n赤 白" } }]));
  });

  it("複数質問は全問をまとめて送信する", async () => {
    const { resolved } = await setup([attention("q", {
      kind: "clarification_question", description: "重複説明",
      payload_json: JSON.stringify({ questions: [
        { question: "Q1", options: [{ label: "A" }] },
        { question: "Q2", options: [{ label: "B" }], is_multi_select: true },
      ] }),
    })]);
    expect(detail().textContent).not.toContain("重複説明");
    fireEvent.click(within(detail()).getByRole("radio"));
    fireEvent.click(within(detail()).getByRole("checkbox"));
    fireEvent.change(within(detail()).getAllByRole("textbox")[1], { target: { value: "C" } });
    fireEvent.click(within(detail()).getByRole("button", { name: "回答を送信" }));
    await waitFor(() => expect(resolved).toEqual([{ attention_id: "q", decision: { kind: "text_response", text: "1. Q1\n回答: A\n2. Q2\n回答: B, C" } }]));
  });

  it("y / a / n / 1-9 のワンキーで回答する", async () => {
    const { resolved } = await setup([
      attention("t1", { blocked_downstream_count: 3 }),
      attention("t2", { blocked_downstream_count: 2 }),
      attention("q", {
        kind: "clarification_question",
        blocked_downstream_count: 1,
        options: [
          { option_id: "o1", label: "First", tone: "neutral" },
          { option_id: "o2", label: "Second", tone: "approve_once" },
        ],
      }),
    ]);
    await press("a");
    await press("n");
    await press("2");
    expect(resolved).toEqual([
      { attention_id: "t1", decision: { kind: "approve_always" } },
      { attention_id: "t2", decision: { kind: "deny" } },
      { attention_id: "q", decision: { kind: "select_option", option_id: "o2" } },
    ]);
  });

  it("approve / deny だけを持つ SQL 書込承認では「常に承認」を出さず a キーを無視する", async () => {
    const sqlOptions: AttentionItem["options"] = [
      { option_id: "approve", label: "Approve once", tone: "approve_once" },
      { option_id: "deny", label: "Deny", tone: "deny" },
    ];
    const { resolved } = await setup([
      attention("sql1", { blocked_downstream_count: 2, options: sqlOptions }),
      attention("sql2", { blocked_downstream_count: 1, options: sqlOptions }),
    ]);
    expect(within(detail()).queryByRole("button", { name: /常に承認/ })).toBeNull();
    expect(within(detail()).getByRole("button", { name: /^承認/ })).toBeTruthy();

    await press("a");
    expect(resolved).toEqual([]);

    await press("y");
    await press("n");
    expect(resolved).toEqual([
      { attention_id: "sql1", decision: { kind: "approve" } },
      { attention_id: "sql2", decision: { kind: "deny" } },
    ]);
  });

  it("テキスト入力フォーカス中・IME 変換中・修飾キー併用時はワンキーを発火しない", async () => {
    const { resolved } = await setup([
      attention("q", { kind: "clarification_question", options: [{ option_id: "o1", label: "Yes", tone: "neutral" }] }),
    ]);
    const textarea = within(detail()).getByRole("textbox");
    await press("1", textarea);
    await press("1", window, { isComposing: true });
    await press("1", window, { ctrlKey: true });
    await press("1", window, { altKey: true });
    expect(resolved).toEqual([]);

    await press("1");
    expect(resolved).toEqual([{ attention_id: "q", decision: { kind: "select_option", option_id: "o1" } }]);
  });

  it("修飾キー付きに割り当て直した承認・拒否で回答し、元の単キーは無効になる", async () => {
    setKeybind("attention.approve", "Mod+KeyY");
    setKeybind("attention.deny", "Alt+KeyY");
    const { resolved } = await setup([attention("t1", { blocked_downstream_count: 1 }), attention("t2")]);
    expect(within(detail()).getByRole("button", { name: /^承認/ }).querySelector("kbd")!.textContent).toBe("Ctrl+Y");
    await press("y", window, { code: "KeyY" });
    await press("n", window, { code: "KeyN" });
    expect(resolved).toEqual([]);

    await press("y", window, { code: "KeyY", ctrlKey: true });
    await press("y", window, { code: "KeyY", altKey: true });
    expect(resolved).toEqual([
      { attention_id: "t1", decision: { kind: "approve" } },
      { attention_id: "t2", decision: { kind: "deny" } },
    ]);
  });

  it("モーダル表示中はワンキー回答を発火しない", async () => {
    const { resolved } = await setup([attention("t1")]);
    const modal = document.createElement("div");
    modal.setAttribute("aria-modal", "true");
    document.body.append(modal);
    await press("y", window, { code: "KeyY" });
    await press("n", window, { code: "KeyN" });
    expect(resolved).toEqual([]);

    modal.remove();
    await press("y", window, { code: "KeyY" });
    expect(resolved).toEqual([{ attention_id: "t1", decision: { kind: "approve" } }]);
  });

  it("キー長押しの自動リピートでは次の項目へ連続回答しない", async () => {
    const { resolved } = await setup([attention("t1", { blocked_downstream_count: 1 }), attention("t2")]);
    await press("y");
    await press("y", window, { repeat: true });
    await press("y", window, { repeat: true });
    expect(resolved).toEqual([{ attention_id: "t1", decision: { kind: "approve" } }]);
  });

  it("自由記述の回答は送信中に入力欄と送信ボタンを無効化し、二重送信しない", async () => {
    let release!: () => void;
    const hold = new Promise<void>((resolve) => (release = resolve));
    const { resolved } = await setup([attention("q", { kind: "clarification_question" })], { hold });
    const textarea = within(detail()).getByRole("textbox") as HTMLTextAreaElement;
    const submit = within(detail()).getByRole("button", { name: "回答を送信" }) as HTMLButtonElement;
    fireEvent.change(textarea, { target: { value: "answer" } });
    await act(async () => {
      fireEvent.submit(submit.form!);
      fireEvent.submit(submit.form!);
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(textarea.disabled).toBe(true);
    expect(submit.disabled).toBe(true);
    await press("y");
    expect(resolved).toEqual([{ attention_id: "q", decision: { kind: "text_response", text: "answer" } }]);
    await act(async () => {
      release();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(resolved).toHaveLength(1);
  });

  it("選択中のワークスペースが削除されたら全ワークスペース表示へ戻す", async () => {
    const { store } = await setup([attention("a1"), attention("a2", { workspace_id: "w2" })], {
      workspaces: [workspace("w1", "repo"), workspace("w2", "other")],
    });
    const select = screen.getByRole("combobox") as HTMLSelectElement;
    fireEvent.change(select, { target: { value: "w2" } });
    expect(titles()).toEqual(["item a2"]);
    act(() => store.onEnvelope({ seq_id: 2, timestamp_ms: 2, event: { type: "workspace_deleted", workspace_id: "w2" } }));
    expect(select.value).toBe("");
    expect(titles()).toEqual(["item a1"]);
  });

  it("接続中の別 PC の要対応を PC バッジと遠隔のワークスペース・セッション名付きで並べ、PC のワークスペースで絞り込める", async () => {
    const remote = attention("peer::pc_b::a9", {
      workspace_id: "peer::pc_b::w9",
      session_id: "peer::pc_b::s9",
      blocked_downstream_count: 2,
    });
    const remoteWorkspace = { ...workspace("peer::pc_b::w9", "remote-repo"), sort_order: 0, is_collapsed: false };
    await setup([attention("a1")], {
      peerStatus: {
        local_peer: { peer_id: "pc_a", display_name: "PC_A", detected_lan_urls: [], lan_listener_active: false },
        group: { group_id: "g1", name: "home", role: "owner", coordinator_url: "https://example.invalid", candidate_urls: [], lan_enabled: false, created_at_ms: 1, updated_at_ms: 1 },
        members: [
          { peer_id: "pc_b", display_name: "Desk PC", role: "member", is_self: false, status: "online", workspace_count: 1, session_count: 1, drivers: [] },
        ],
        peer_workspaces: [{ peer_id: "pc_b", peer_name: "Desk PC", workspace: remoteWorkspace }],
        peer_sessions: [
          {
            peer_id: "pc_b",
            peer_name: "Desk PC",
            session: {
              session_id: "peer::pc_b::s9",
              workspace_id: "peer::pc_b::w9",
              driver_id: "mock",
              title: "Remote chat",
              status: "idle",
              target: { kind: "local", working_dir: "/remote" },
              sort_order: 0,
              project_sort_order: 0,
              created_at_ms: 1,
              updated_at_ms: 1,
            },
          },
        ],
        peer_attentions: [{ peer_id: "pc_b", peer_name: "Desk PC", item: remote }],
      },
    });
    expect(titles()).toEqual(["item peer::pc_b::a9", "item a1"]);
    const rows = screen.getAllByRole("button", { name: /^item / });
    expect(within(rows[0]).getByText("PC: Desk PC")).toBeTruthy();
    expect(within(rows[0]).getByText(/Remote chat/)).toBeTruthy();
    expect(within(rows[1]).queryByText(/PC:/)).toBeNull();
    expect(within(detail()).getByText("PC: Desk PC")).toBeTruthy();
    expect(within(detail()).getByText(/remote-repo · Remote chat/)).toBeTruthy();

    const select = screen.getByRole("combobox") as HTMLSelectElement;
    expect(within(select).getByRole("option", { name: "remote-repo · PC: Desk PC" })).toBeTruthy();
    fireEvent.change(select, { target: { value: "peer::pc_b::w9" } });
    expect(titles()).toEqual(["item peer::pc_b::a9"]);
  });

  it("前の項目の操作エラーを別の項目へ持ち越さない", async () => {
    await setup([attention("a1", { blocked_downstream_count: 1 }), attention("a2")], { failIds: ["a1"] });
    await press("y");
    expect(within(detail()).getByRole("alert").textContent).toBe("denied");
    fireEvent.click(screen.getByRole("button", { name: /^item a2/ }));
    expect(within(detail()).getByRole("heading").textContent).toBe("item a2");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("SecretInput はマスク入力で送信し、送信後に state と DOM の値を即座に空にする。選択中はワンキーを抑止する", async () => {
    const { store, resolved } = await setup([attention("secret", { kind: "secret_input" })]);
    await press("y");
    expect(resolved).toEqual([]);

    const input = detail().querySelector("input")!;
    expect(input.type).toBe("password");
    expect(input.autocomplete).toBe("new-password");
    fireEvent.change(input, { target: { value: "s3cr3t" } });
    expect(input.value).toBe("s3cr3t");

    await act(async () => {
      fireEvent.click(within(detail()).getByRole("button", { name: "送信" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(resolved).toEqual([{ attention_id: "secret", decision: { kind: "secret_response", value: "s3cr3t" } }]);
    expect(input.value).toBe("");
    expect(JSON.stringify(store.getState())).not.toContain("s3cr3t");
  });

  it("一覧ペインを折りたたむと操作不能にして詳細ペイン左上へ件数付きの再表示ボタンを出し、1 クリックで戻す", async () => {
    await setup([attention("a"), attention("b"), attention("done", { status: "resolved" })]);
    expect(inbox().getAttribute("data-list-collapsed")).toBe("false");
    expect(expandButton()).toBeNull();

    const collapse = within(document.querySelector<HTMLElement>(".inbox-toolbar")!).getByRole("button", {
      name: "一覧を折りたたむ",
    });
    expect(collapse.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(collapse);

    expect(inbox().getAttribute("data-list-collapsed")).toBe("true");
    expect(listPane().getAttribute("aria-hidden")).toBe("true");
    expect(listPane().hasAttribute("inert")).toBe(true);
    const expand = expandButton()!;
    expect(expand.getAttribute("aria-label")).toBe("受信箱一覧を表示");
    expect(expand.textContent).toContain("受信箱一覧を表示");
    expect(expand.querySelector(".inbox-expand-count")!.textContent).toBe("2");
    expect(localStorage.getItem(LIST_COLLAPSED_KEY)).toBe("true");

    fireEvent.click(expand);
    expect(inbox().getAttribute("data-list-collapsed")).toBe("false");
    expect(listPane().hasAttribute("inert")).toBe(false);
    expect(listPane().hasAttribute("aria-hidden")).toBe(false);
    expect(expandButton()).toBeNull();
    expect(localStorage.getItem(LIST_COLLAPSED_KEY)).toBeNull();
  });

  it("未対応がない空状態でも再表示ボタンを出して一覧を再展開でき、件数バッジは出さない", async () => {
    await setup([]);
    fireEvent.click(screen.getByRole("button", { name: "一覧を折りたたむ" }));
    expect(screen.getByText("項目を選択してください。")).toBeTruthy();
    const expand = expandButton()!;
    expect(expand.querySelector(".inbox-expand-count")).toBeNull();
    fireEvent.click(expand);
    expect(inbox().getAttribute("data-list-collapsed")).toBe("false");
  });

  it("折りたたみ状態を再読み込み後も復元する", async () => {
    const first = await setup([attention("a")]);
    fireEvent.click(screen.getByRole("button", { name: "一覧を折りたたむ" }));
    first.view.unmount();

    await setup([attention("a")]);
    expect(inbox().getAttribute("data-list-collapsed")).toBe("true");
    expect(expandButton()).not.toBeNull();
  });

  it("モバイル 1 ペイン幅へ切り替わると折りたたみボタンを隠し inert と aria-hidden を解除する", async () => {
    let matches = false;
    const listeners: Array<() => void> = [];
    const origMatchMedia = window.matchMedia;
    window.matchMedia = vi.fn().mockImplementation(() => ({
      get matches() {
        return matches;
      },
      addEventListener: (_: string, fn: () => void) => listeners.push(fn),
      removeEventListener: vi.fn(),
    }));
    try {
      await setup([attention("a")]);
      fireEvent.click(screen.getByRole("button", { name: "一覧を折りたたむ" }));
      expect(listPane().hasAttribute("inert")).toBe(true);
      act(() => {
        matches = true;
        for (const fn of listeners) fn();
      });
      expect(screen.queryByRole("button", { name: "一覧を折りたたむ" })).toBeNull();
      expect(listPane().hasAttribute("inert")).toBe(false);
      expect(listPane().getAttribute("aria-hidden")).not.toBe("true");
    } finally {
      window.matchMedia = origMatchMedia;
    }
  });

  it("agent_task はクイック選択肢・自由回答・セッションを開くボタンをすべて利用できる", async () => {
    const onOpenSession = vi.fn();
    const { resolved } = await setup(
      [
        attention("task1", {
          kind: "agent_task",
          title: "PR 確認タスク",
          options: [{ option_id: "acknowledge", label: "確認済み", tone: "approve_once" }],
        }),
      ],
      { onOpenSession },
    );

    expect(within(detail()).getByText("確認タスク")).toBeTruthy();
    fireEvent.click(within(detail()).getByRole("button", { name: "セッションを開く" }));
    expect(onOpenSession).toHaveBeenCalledWith("w1", "s1");

    const textarea = detail().querySelector("textarea")!;
    fireEvent.change(textarea, { target: { value: "LGTM です" } });
    await act(async () => {
      fireEvent.click(within(detail()).getByRole("button", { name: "回答を送信" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(resolved).toEqual([{ attention_id: "task1", decision: { kind: "text_response", text: "LGTM です" } }]);
  });

  it("バックグラウンド完了の返答待ちセッションを表示し、セッションを開く・確認済みにするで消化できる", async () => {
    const onOpenSession = vi.fn();
    const runningSession: SessionSummary = {
      session_id: "s_bg",
      workspace_id: "w1",
      driver_id: "mock",
      title: "背景調査セッション",
      status: "running",
      target: { kind: "local", working_dir: "/w1" },
      sort_order: 0,
      project_sort_order: 0,
      created_at_ms: 1,
      updated_at_ms: 1,
    };
    const { store } = await setup([], { sessions: [runningSession], onOpenSession });

    act(() => {
      store.onEnvelope({
        seq_id: 2,
        timestamp_ms: Date.now(),
        event: { type: "session_updated", session: { ...runningSession, status: "idle" } },
      });
    });

    expect(within(listPane()).getByText("背景調査セッション")).toBeTruthy();
    await act(async () => store.ensureSessionEvents("s_bg"));
    expect(detail().querySelector("p.inbox-description")).toBeTruthy();
    expect(within(detail()).getByText("返答待ち")).toBeTruthy();

    fireEvent.click(within(detail()).getByRole("button", { name: "セッションを開く" }));
    expect(onOpenSession).toHaveBeenCalledWith("w1", "s_bg");
    expect(store.getState().unreadReplySessions).toEqual({});

    // 再度完了させ、今度は「確認済みにする」で閉じる
    act(() => {
      store.onEnvelope({
        seq_id: 3,
        timestamp_ms: Date.now(),
        event: { type: "agent_event", session_id: "s_bg", event: { kind: "turn_started", turn_id: "t1" } },
      });
      store.onEnvelope({
        seq_id: 4,
        timestamp_ms: Date.now(),
        event: { type: "agent_event", session_id: "s_bg", event: { kind: "text_delta", turn_id: "t1", delta: "**完了**" } },
      });
      store.onEnvelope({
        seq_id: 5,
        timestamp_ms: Date.now(),
        event: { type: "agent_event", session_id: "s_bg", event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } },
      });
    });
    expect((await screen.findByText("完了")).closest(".inbox-rich-description strong")).toBeTruthy();
    expect(within(detail()).getByText("返答待ち")).toBeTruthy();
    fireEvent.click(within(detail()).getByRole("button", { name: "確認済みにする" }));
    expect(store.getState().unreadReplySessions).toEqual({});
    expect(screen.getByText("対応が必要な項目はありません。")).toBeTruthy();
  });

  it("未処理の要対応があるセッションは返答待ちに重複させず、解決後に返答待ちとして出す", async () => {
    const session: SessionSummary = {
      session_id: "s_bg",
      workspace_id: "w1",
      driver_id: "mock",
      title: "背景調査セッション",
      status: "running",
      target: { kind: "local", working_dir: "/w1" },
      sort_order: 0,
      project_sort_order: 0,
      created_at_ms: 1,
      updated_at_ms: 1,
    };
    const question = attention("q", { session_id: "s_bg", kind: "clarification_question" });
    const { store } = await setup([question], { sessions: [session] });
    const rows = () => listPane().querySelectorAll(".inbox-item");

    act(() =>
      store.onEnvelope({ seq_id: 2, timestamp_ms: 2, event: { type: "session_updated", session: { ...session, status: "idle" } } }),
    );
    expect(store.getState().unreadReplySessions).toEqual({ s_bg: 2 });
    expect(rows()).toHaveLength(1);
    expect(titles()).toEqual(["item q"]);

    act(() =>
      store.onEnvelope({ seq_id: 3, timestamp_ms: 3, event: { type: "attention_updated", item: { ...question, status: "resolved" } } }),
    );
    expect(rows()).toHaveLength(1);
    expect(within(detail()).getByText("返答待ち")).toBeTruthy();
  });

  it("選択中の返答待ちセッションが消えたとき未処理の要対応へフォールバックし、非ブロッキング内部 payload は表示しない", async () => {
    const runningSession: SessionSummary = {
      session_id: "s_bg2",
      workspace_id: "w1",
      driver_id: "mock",
      title: "背景調査 2",
      status: "running",
      target: { kind: "local", working_dir: "/w1" },
      sort_order: 0,
      project_sort_order: 0,
      created_at_ms: 1,
      updated_at_ms: 1,
    };
    const { store } = await setup(
      [
        attention("nb_task", {
          kind: "agent_task",
          title: "非ブロッキング確認タスク",
          payload_json: JSON.stringify({ non_blocking: true }),
          options: [{ option_id: "acknowledge", label: "Acknowledge", tone: "approve_once" }],
        }),
      ],
      { sessions: [runningSession] },
    );

    // 内部フラグのみの payload_json は <pre> に表示しない
    expect(detail().querySelector("pre.code")).toBeNull();
    // デフォルト acknowledge ボタンは現在のロケール（ja）へローカライズされる
    expect(within(detail()).getByRole("button", { name: /確認済み/ })).toBeTruthy();

    // 返答待ちセッションを出現させて選択する
    act(() => {
      store.onEnvelope({
        seq_id: 2,
        timestamp_ms: Date.now(),
        event: { type: "session_updated", session: { ...runningSession, status: "idle" } },
      });
    });
    fireEvent.click(within(listPane()).getByText("背景調査 2"));
    expect(within(detail()).getByText("返答待ち")).toBeTruthy();

    // 選択中の返答待ちセッションが再び running になって一覧から消えたら、先頭の要対応へフォールバックする
    act(() => {
      store.onEnvelope({
        seq_id: 3,
        timestamp_ms: Date.now(),
        event: { type: "session_updated", session: { ...runningSession, status: "running" } },
      });
    });
    expect(within(detail()).getByText("非ブロッキング確認タスク")).toBeTruthy();
    expect(screen.queryByText("項目を選択してください。")).toBeNull();
  });

  it("一覧は一行のテキストにし、詳細では生 HTML と危険なリンクを無効にする", async () => {
    await setup([
      attention("md", {
        title: "**確認**\n[資料](https://example.org)",
        description: "**説明** [資料](https://example.org) [危険](javascript:alert(1))\n\n<script>alert(1)</script>\n\n<div>本文</div>",
      }),
    ]);
    const card = listPane().querySelector("button.inbox-item")!;
    expect(card.querySelector(".inbox-item-title")?.textContent?.trim()).toBe("確認 資料");
    expect(card.querySelector("a, button")).toBeNull();
    const body = detail().querySelector(".inbox-rich-description")!;
    expect(body.querySelector("strong")?.textContent).toBe("説明");
    expect(body.querySelector("script, a[href^='javascript:']")).toBeNull();
    expect(body.textContent).toContain("<script>alert(1)</script>");
    expect(body.textContent).toContain("<div>本文</div>");
    expect(body.querySelector(".rm-blocked-link")?.textContent).toContain("危険");
    expect(body.querySelector("a.rm-link")?.textContent).toBe("資料");
  });

  it("確認質問では AskUserQuestion 等の内部 payload_json を生 JSON 表示せず、選択肢の説明を読みやすく表示する", async () => {
    const { resolved } = await setup([
      attention("ask_1", {
        kind: "clarification_question",
        title: "水車を回せるようにしますか？",
        description: "Question 1/3",
        payload_json: JSON.stringify({
          request_id: "req-ask-001",
          tool_name: "AskUserQuestion",
          question_index: 0,
          total_questions: 3,
          question: { header: "水車", question: "水車を回せるようにしますか？" },
        }),
        options: [
          { option_id: "no", label: "回らない (推奨)", description: "**流れのある水のみで回転します**", tone: "approve_once" },
          { option_id: "yes", label: "回る", description: "静水面でも回転を許可します", tone: "neutral" },
        ],
      }),
    ]);

    expect(detail().querySelector("pre.code")).toBeNull();
    expect(detail().textContent).not.toContain("request_id");
    expect(detail().textContent).not.toContain("AskUserQuestion");
    expect(within(detail()).getByText("Question 1/3")).toBeTruthy();
    expect(detail().querySelector(".inbox-rich-option-desc strong")?.textContent).toBe("流れのある水のみで回転します");
    expect(detail().querySelectorAll(".rm-toolbar")).toHaveLength(1);
    expect(detail().querySelector(".inbox-rich-option-desc .rm-toolbar")).toBeNull();
    expect(within(detail()).getByText("静水面でも回転を許可します")).toBeTruthy();

    fireEvent.click(within(detail()).getByRole("button", { name: /回らない \(推奨\)/ }));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(resolved).toEqual([{ attention_id: "ask_1", decision: { kind: "select_option", option_id: "no" } }]);
  });

  it("ツール承認では内部 ID の生 JSON を出さず、コマンド・作業ディレクトリ・危険バッジを構造化表示する", async () => {
    await setup([
      attention("cmd_1", {
        kind: "tool_approval",
        title: "コマンド実行: cargo test --workspace",
        description: "ワークスペースのテストを実行します",
        payload_json: JSON.stringify({
          request_method: "item/commandExecution/requestApproval",
          command: "cargo test --workspace",
          cwd: "/workspace/repo",
          dangerous: true,
          item_id: "item_internal_777",
        }),
      }),
    ]);

    expect(detail().textContent).not.toContain("request_method");
    expect(detail().textContent).not.toContain("item_internal_777");
    expect(within(detail()).getByText("危険な操作")).toBeTruthy();
    expect(within(detail()).getByText("作業ディレクトリ")).toBeTruthy();
    expect(within(detail()).getByText("/workspace/repo")).toBeTruthy();
    expect(within(detail()).getByText("コマンド")).toBeTruthy();
    expect(detail().querySelector("pre.code")!.textContent).toBe("cargo test --workspace");
  });

  it("破損した payload_json や秘密入力の payload_json も生文字列として露出しない", async () => {
    await setup([
      attention("bad_1", {
        kind: "tool_approval",
        blocked_downstream_count: 1,
        title: "破損テスト",
        payload_json: "{not-valid-json",
      }),
      attention("sec_1", {
        kind: "secret_input",
        title: "トークン入力",
        payload_json: JSON.stringify({ request_id: "hidden-req", hint: "should-not-leak" }),
      }),
    ]);

    expect(detail().querySelector("pre.code")).toBeNull();
    expect(detail().textContent).not.toContain("not-valid-json");

    fireEvent.click(screen.getByRole("button", { name: /^トークン入力/ }));
    expect(detail().querySelector("pre.code")).toBeNull();
    expect(detail().textContent).not.toContain("should-not-leak");
  });
});
