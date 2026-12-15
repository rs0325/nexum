import type {
  ImportCandidateSummary,
  ImportExecuteParams,
  ImportExecuteResult,
  ImportPreviewResult,
  SessionSummary,
  WorkspaceRecord,
} from "@nexum/rpc-types";
import { act, cleanup, fireEvent, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DaemonRpcError } from "../daemon-client/http";
import { deferred, mountPanel, settle } from "../panels/remoteTestSupport";
import SessionImportModal from "./SessionImportModal";

function candidate(overrides: Partial<ImportCandidateSummary>): ImportCandidateSummary {
  return {
    source_kind: "claude_code",
    source_path: "/logs/a.jsonl",
    source_display_hint: "a.jsonl",
    source_session_key: "k1",
    workspace_will_be_created: false,
    file_size_bytes: 2048,
    already_imported: false,
    native_resume_available: false,
    ...overrides,
  };
}

const candidates: ImportCandidateSummary[] = [
  candidate({
    title: "Fix login bug",
    cwd_hint: "/w",
    matched_workspace_id: "w1",
    matched_workspace_name: "repo",
    modified_at_ms: 30,
  }),
  candidate({
    source_kind: "cursor",
    source_path: "/db/state.vscdb",
    source_display_hint: "state.vscdb",
    source_session_key: "c1",
    title: "Refactor parser",
    cwd_hint: "/projects/parser",
    resolved_workspace_root: "/projects/parser",
    workspace_will_be_created: true,
    modified_at_ms: 20,
  }),
  candidate({
    source_kind: "cursor",
    source_path: "/db/state.vscdb",
    source_display_hint: "state.vscdb",
    source_session_key: "c2",
    title: "No folder chat",
    modified_at_ms: 10,
  }),
  candidate({
    source_kind: "t3_code",
    source_path: "/exports/thread.json",
    source_display_hint: "thread.json",
    source_session_key: "t1",
    title: "Old thread",
    matched_workspace_id: "w1",
    already_imported: true,
    existing_session_id: "s-old",
  }),
];

const preview: ImportPreviewResult = {
  source_kind: "claude_code",
  source_path: "/logs/a.jsonl",
  source_session_key: "k1",
  title: "Fix login bug",
  workspace_will_be_created: false,
  turn_count: 2,
  message_count: 4,
  event_count: 6,
  skipped_lines: 0,
  native_resume_available: false,
  first_messages: [{ role: "user", excerpt: "login fails on Safari" }],
  last_messages: [{ role: "assistant", excerpt: "fixed cookie flags" }],
};

const repo: WorkspaceRecord = { workspace_id: "w1", name: "repo", root_path: "/w", is_git_repo: false, sort_order: 0, is_collapsed: false, created_at_ms: 1, updated_at_ms: 1 };

function workspaceFor(params: ImportExecuteParams): WorkspaceRecord {
  if (params.workspace_id === "w1" || params.source_session_key === "k1") return repo;
  const root = params.workspace_root_override ?? "/projects/parser";
  return { ...repo, workspace_id: `ws:${root}`, name: root.split("/").pop()!, root_path: root };
}

function executeResult(params: ImportExecuteParams): ImportExecuteResult {
  const workspace = workspaceFor(params);
  const session: SessionSummary = {
    session_id: `s-${params.source_session_key}`,
    workspace_id: workspace.workspace_id,
    driver_id: "claude-cli",
    title: `Session ${params.source_session_key}`,
    status: "idle",
    target: { kind: "local", working_dir: workspace.root_path },
    sort_order: 0,
    project_sort_order: 0,
    created_at_ms: 1,
    updated_at_ms: 2,
  };
  return {
    import_record: {} as ImportExecuteResult["import_record"],
    session,
    workspace,
    workspace_created: workspace !== repo,
    continuation_mode: "direct_handover",
  };
}

const candidateButton = (title: RegExp) =>
  [...document.querySelectorAll<HTMLElement>(".rpwa-candidate")].find((b) => title.test(b.textContent ?? ""));
const rowOf = (title: RegExp) => candidateButton(title)!.closest("li") as HTMLElement;

describe("SessionImportModal", () => {
  afterEach(() => {
    cleanup();
    delete window.__TAURI_INTERNALS__;
  });

  it("旧フォーク UI とネイティブ再開トグルを持たず、12 ツールのチップと件数で絞り込み・検索できる", async () => {
    const { callsOf } = await mountPanel(
      { "import.discover": () => ({ candidates }) },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    expect(document.querySelector("[data-session-import-root]")).not.toBeNull();
    expect(callsOf("import.discover")).toEqual([{}]);
    expect(screen.queryByText("別のエージェントで続ける")).toBeNull();
    expect(screen.queryByText(/フォーク/)).toBeNull();
    expect(screen.queryByText(/ネイティブ再開/)).toBeNull();

    const chips = within(screen.getByRole("group", { name: "ツールで絞り込む" })).getAllByRole("button");
    expect(chips.map((c) => c.textContent)).toEqual([
      "すべて4",
      "T3 Code1",
      "Antigravity (AGY)0",
      "Claude Code1",
      "Codex0",
      "Gemini CLI0",
      "OpenCode0",
      "Cursor2",
      "GitHub Copilot Chat0",
      "Cline0",
      "Roo Code0",
      "Continue0",
      "Aider0",
    ]);

    fireEvent.click(screen.getByRole("button", { name: /^Cursor\d+$/ }));
    expect(candidateButton(/Fix login bug/)).toBeUndefined();
    expect(candidateButton(/Refactor parser/)).toBeDefined();
    expect(candidateButton(/No folder chat/)).toBeDefined();

    fireEvent.click(screen.getByRole("button", { name: /^すべて\d+$/ }));
    fireEvent.change(screen.getByRole("searchbox", { name: "会話を検索" }), { target: { value: "parser" } });
    expect(candidateButton(/Fix login bug/)).toBeUndefined();
    expect(candidateButton(/Refactor parser/)).toBeDefined();

    fireEvent.change(screen.getByRole("searchbox", { name: "会話を検索" }), { target: { value: "REPO" } });
    expect(candidateButton(/Fix login bug/)).toBeDefined();
    expect(candidateButton(/Refactor parser/)).toBeUndefined();

    fireEvent.change(screen.getByRole("searchbox", { name: "会話を検索" }), { target: { value: "zzz" } });
    expect(screen.getByText("条件に一致する会話はありません。")).toBeTruthy();
  });

  it("既存 WS への自動割当・WS 自動作成・フォルダ指定要否と引き継ぎ済みをバッジで示す", async () => {
    const onOpenSession = vi.fn();
    await mountPanel(
      { "import.discover": () => ({ candidates }) },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    expect(within(rowOf(/Fix login bug/)).getByText("既存WSに自動割当: repo")).toBeTruthy();
    expect(within(rowOf(/Refactor parser/)).getByText("WSを自動作成: parser")).toBeTruthy();
    expect(within(rowOf(/No folder chat/)).getByText("フォルダ指定が必要")).toBeTruthy();

    const old = rowOf(/Old thread/);
    expect(within(old).getByText("引き継ぎ済み")).toBeTruthy();
    expect(within(old).queryByRole("checkbox")).toBeNull();
    fireEvent.click(within(old).getByRole("button", { name: "「Old thread」を開く" }));
    expect(onOpenSession).toHaveBeenCalledWith("w1", "s-old");
  });

  it("「このまま引き継ぐ」1 クリックで workspace_id なしに引き継ぎ、作成された WS のセッションへ遷移する", async () => {
    const onOpenSession = vi.fn();
    const { callsOf, store } = await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.execute": (params) => executeResult(params as ImportExecuteParams),
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "「Refactor parser」をこのまま引き継ぐ" }));
    await settle();
    expect(callsOf("import.execute")).toEqual([
      { source_kind: "cursor", source_path: "/db/state.vscdb", source_session_key: "c1" },
    ]);
    expect(onOpenSession).toHaveBeenCalledWith("ws:/projects/parser", "s-c1");
    // アクティブ WS の切替は onOpenSession を受けた App が行う。
    expect(store.getState().activeWorkspaceId).toBe("w1");
    expect(store.getState().sessions["s-c1"]).toBeDefined();
  });

  it("行を選ぶとプレビューを表示し、プレビューからも引き継げる", async () => {
    const onOpenSession = vi.fn();
    const { callsOf } = await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.preview": () => preview,
        "import.execute": (params) => executeResult(params as ImportExecuteParams),
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    fireEvent.click(candidateButton(/Fix login bug/)!);
    await screen.findByText("2 ターン・4 メッセージ");
    expect(callsOf("import.preview")).toEqual([{ source_kind: "claude_code", source_path: "/logs/a.jsonl", source_session_key: "k1" }]);
    expect(screen.getByText("login fails on Safari")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "このまま引き継ぐ" }));
    await settle();
    expect(onOpenSession).toHaveBeenCalledWith("w1", "s-k1");
  });

  it("作業フォルダ不明の候補は 1 クリックでフォルダ指定欄を開き、指定したフォルダか既存 WS で引き継ぐ", async () => {
    const onOpenSession = vi.fn();
    const { callsOf } = await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.preview": () => ({ ...preview, source_kind: "cursor", source_session_key: "c2", title: "No folder chat" }),
        "import.execute": (params) => executeResult(params as ImportExecuteParams),
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    expect((within(rowOf(/No folder chat/)).getByRole("checkbox") as HTMLInputElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "「No folder chat」をこのまま引き継ぐ" }));
    await settle();
    expect(callsOf("import.execute")).toEqual([]);
    expect(screen.getByText(/作業フォルダを特定できませんでした/)).toBeTruthy();
    const continueButton = () => screen.getByRole("button", { name: "このまま引き継ぐ" }) as HTMLButtonElement;
    expect(continueButton().disabled).toBe(true);
    expect(screen.getByRole("button", { name: "プロジェクトフォルダを参照" })).toBeTruthy();

    fireEvent.change(screen.getByLabelText("プロジェクトフォルダ"), { target: { value: "/projects/rescued" } });
    fireEvent.click(continueButton());
    await settle();
    expect(callsOf("import.execute")[0]).toEqual({
      source_kind: "cursor",
      source_path: "/db/state.vscdb",
      source_session_key: "c2",
      workspace_root_override: "/projects/rescued",
    });
    expect(onOpenSession).toHaveBeenCalledWith("ws:/projects/rescued", "s-c2");
  });

  it("InvalidParams で失敗した候補はフォルダ指定を求め、既存 WS を選んで再実行できる", async () => {
    let attempt = 0;
    const { callsOf } = await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.preview": () => preview,
        "import.execute": (params) => {
          if (++attempt === 1) throw new DaemonRpcError({ code: "invalid_params", message: "cwd missing" });
          return executeResult(params as ImportExecuteParams);
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "「Refactor parser」をこのまま引き継ぐ" }));
    await settle();
    expect(within(rowOf(/Refactor parser/)).getByText("フォルダ指定が必要")).toBeTruthy();
    fireEvent.change(screen.getByLabelText("割り当て先ワークスペース"), { target: { value: "w1" } });
    expect(screen.queryByLabelText("プロジェクトフォルダ")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "このまま引き継ぐ" }));
    await settle();
    expect(callsOf("import.execute")[1]).toMatchObject({ source_session_key: "c1", workspace_id: "w1" });
  });

  it("複数選択を最新更新順に一括で引き継ぎ、進捗を示して先頭のセッションを開く", async () => {
    const onOpenSession = vi.fn();
    const pending: ReturnType<typeof deferred<ImportExecuteResult>>[] = [];
    const { callsOf } = await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.execute": () => {
          const d = deferred<ImportExecuteResult>();
          pending.push(d);
          return d.promise;
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    fireEvent.click(screen.getByRole("checkbox", { name: "「Refactor parser」を選択" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "「Fix login bug」を選択" }));
    fireEvent.click(screen.getByRole("button", { name: "選択した 2 件を引き継ぐ" }));
    await settle();
    expect(screen.getByText("引き継ぎ中 1 / 2")).toBeTruthy();
    const params = () => callsOf("import.execute") as ImportExecuteParams[];
    await act(async () => pending[0].resolve(executeResult(params()[0])));
    await settle();
    expect(screen.getByText("引き継ぎ中 2 / 2")).toBeTruthy();
    await act(async () => pending[1].resolve(executeResult(params()[1])));
    await settle();
    expect(params().map((p) => p.source_session_key)).toEqual(["k1", "c1"]);
    expect(onOpenSession).toHaveBeenCalledTimes(1);
    expect(onOpenSession).toHaveBeenCalledWith("w1", "s-k1");
  });

  it("一括引継ぎは 1 件失敗しても残りを続け、失敗のサマリーと引き継げた会話を開く導線を示す", async () => {
    const onOpenSession = vi.fn();
    const { callsOf } = await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.execute": (params) => {
          const p = params as ImportExecuteParams;
          if (p.source_session_key === "k1") throw new DaemonRpcError({ code: "import_parse_failed", message: "broken log" });
          return executeResult(p);
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    fireEvent.click(screen.getByRole("checkbox", { name: "「Fix login bug」を選択" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "「Refactor parser」を選択" }));
    fireEvent.click(screen.getByRole("button", { name: "選択した 2 件を引き継ぐ" }));
    await settle();
    expect(callsOf("import.execute")).toHaveLength(2);
    expect(onOpenSession).not.toHaveBeenCalled();
    expect(screen.getByText("1 件を引き継げませんでした。残りの会話は引き継ぎ済みです。")).toBeTruthy();
    expect(screen.getByText("取り込むファイルを解析できません")).toBeTruthy();
    expect(screen.queryByText(/broken log/)).toBeNull();
    expect(within(rowOf(/Refactor parser/)).getByText("引き継ぎ済み")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "「Session c1」を開く" }));
    expect(onOpenSession).toHaveBeenCalledWith("ws:/projects/parser", "s-c1");
  });

  it("ワークスペース 0 件でも検出・引継ぎでき、作成された WS をアクティブにする", async () => {
    const onOpenSession = vi.fn();
    const { store } = await mountPanel(
      {
        "workspace.list": () => ({ workspaces: [] }),
        "import.discover": () => ({ candidates: [candidates[1]] }),
        "import.execute": (params) => executeResult(params as ImportExecuteParams),
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    expect(store.getState().workspaceOrder).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "「Refactor parser」をこのまま引き継ぐ" }));
    await settle();
    expect(store.getState().workspaceOrder).toEqual(["ws:/projects/parser"]);
    expect(store.getState().activeWorkspaceId).toBe("ws:/projects/parser");
    expect(onOpenSession).toHaveBeenCalledWith("ws:/projects/parser", "s-c1");
  });

  it("探索パスは PathPickerInput のフォルダ参照・会話ログファイル参照で選び、再検出に渡す", async () => {
    const invoke = vi.fn(async () => ({ canceled: false, path: "/exports/state.vscdb" }));
    window.__TAURI_INTERNALS__ = { invoke } as unknown as TauriInternals;
    const { callsOf } = await mountPanel(
      { "import.discover": () => ({ candidates }) },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    expect(screen.getByRole("button", { name: "探索パスを参照" }).textContent).toBe("フォルダを参照…");
    fireEvent.click(screen.getByRole("button", { name: "ファイルを参照…" }));
    await settle();
    expect(invoke).toHaveBeenCalledWith("desktop_pick_file", {
      title: "ファイルを選択",
      defaultPath: "/w",
      filters: [{ name: "会話ログ", extensions: ["sqlite", "sqlite3", "db", "vscdb", "jsonl", "json", "md"] }],
    });
    expect((screen.getByLabelText("探索パス") as HTMLInputElement).value).toBe("/exports/state.vscdb");
    fireEvent.click(screen.getByRole("button", { name: "再検出" }));
    await settle();
    expect(callsOf("import.discover")[1]).toEqual({ custom_path: "/exports/state.vscdb" });
  });

  it("候補を高速に切り替えると、遅れて届いた古いプレビュー応答を破棄して最新の選択だけを表示する", async () => {
    const pending = new Map<string, ReturnType<typeof deferred<ImportPreviewResult>>>();
    await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.preview": (params) => {
          const d = deferred<ImportPreviewResult>();
          pending.set((params as { source_session_key: string }).source_session_key, d);
          return d.promise;
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(candidateButton(/Fix login bug/)!);
    fireEvent.click(candidateButton(/Refactor parser/)!);
    await act(async () => {
      pending.get("c1")!.resolve({ ...preview, source_kind: "cursor", title: "Thread B", turn_count: 5 });
    });
    await screen.findByText("5 ターン・4 メッセージ");
    await act(async () => {
      pending.get("k1")!.reject(new Error("stale failure"));
    });
    await settle();
    expect(screen.getByText("Thread B")).toBeTruthy();
    expect(screen.queryByText("2 ターン・4 メッセージ")).toBeNull();
    expect(screen.queryByText(/stale failure/)).toBeNull();
  });

  it("引継ぎ応答がモーダルを閉じた後に届いてもセッションを開かない", async () => {
    const execute = deferred<ImportExecuteResult>();
    const onOpenSession = vi.fn();
    const { view } = await mountPanel(
      { "import.discover": () => ({ candidates }), "import.execute": () => execute.promise },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "「Fix login bug」をこのまま引き継ぐ" }));
    view.unmount();
    await act(async () =>
      execute.resolve(executeResult({ source_kind: "claude_code", source_path: "/logs/a.jsonl", source_session_key: "k1" })),
    );
    await settle();
    expect(onOpenSession).not.toHaveBeenCalled();
  });

  it("引継ぎ中にモーダルを閉じた後で別 WS への完了応答が届いても activeWorkspaceId を変えない", async () => {
    const execute = deferred<ImportExecuteResult>();
    const { store, view } = await mountPanel(
      { "import.discover": () => ({ candidates }), "import.execute": () => execute.promise },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    expect(store.getState().activeWorkspaceId).toBe("w1");
    fireEvent.click(screen.getByRole("button", { name: "「Refactor parser」をこのまま引き継ぐ" }));
    view.unmount();
    await act(async () =>
      execute.resolve(executeResult({ source_kind: "cursor", source_path: "/db/state.vscdb", source_session_key: "c1" })),
    );
    await settle();
    expect(store.getState().activeWorkspaceId).toBe("w1");
    expect(store.getState().workspaceOrder).toEqual(["w1", "ws:/projects/parser"]);
  });

  it("一括引継ぎが全件失敗した場合は残りを引き継ぎ済みと示さず、全件失敗の文言を出す", async () => {
    const onOpenSession = vi.fn();
    await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.execute": () => {
          throw new DaemonRpcError({ code: "import_parse_failed", message: "broken log" });
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    fireEvent.click(screen.getByRole("checkbox", { name: "「Fix login bug」を選択" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "「Refactor parser」を選択" }));
    fireEvent.click(screen.getByRole("button", { name: "選択した 2 件を引き継ぐ" }));
    await settle();
    expect(screen.getByText("2 件の会話をいずれも引き継げませんでした。")).toBeTruthy();
    expect(screen.queryByText(/残りの会話は引き継ぎ済みです/)).toBeNull();
    expect(onOpenSession).not.toHaveBeenCalled();
  });

  it("既存 WS に自動割当された候補も InvalidParams で失敗するとフォルダ指定が必要バッジへ切り替える", async () => {
    await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.preview": () => preview,
        "import.execute": () => {
          throw new DaemonRpcError({ code: "invalid_params", message: "workspace missing" });
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "「Fix login bug」をこのまま引き継ぐ" }));
    await settle();
    const row = rowOf(/Fix login bug/);
    expect(within(row).getByText("フォルダ指定が必要")).toBeTruthy();
    expect(within(row).queryByText("既存WSに自動割当: repo")).toBeNull();
  });

  it("アクティブ WS とは別 WS に属する引き継ぎ済み候補の「開く」は該当 WS のセッションを開く", async () => {
    const other: WorkspaceRecord = { ...repo, workspace_id: "w2", name: "other", root_path: "/other" };
    const old: SessionSummary = {
      session_id: "s-old",
      workspace_id: "w2",
      driver_id: "claude-cli",
      title: "Old thread",
      status: "idle",
      target: { kind: "local", working_dir: "/other" },
      sort_order: 0,
      project_sort_order: 0,
      created_at_ms: 1,
      updated_at_ms: 1,
    };
    const onOpenSession = vi.fn();
    const { store } = await mountPanel(
      {
        "workspace.list": () => ({ workspaces: [repo, other] }),
        "session.list": () => ({ sessions: [old] }),
        "import.discover": () => ({ candidates: [candidate({ title: "Old thread", already_imported: true, existing_session_id: "s-old" })] }),
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    expect(store.getState().activeWorkspaceId).toBe("w1");
    fireEvent.click(within(rowOf(/Old thread/)).getByRole("button", { name: "「Old thread」を開く" }));
    expect(onOpenSession).toHaveBeenCalledWith("w2", "s-old");
  });

  it("個別ツールチップの初回選択時だけ source_kinds で再探索し、重複排除して更新日時順にマージする", async () => {
    const extra = candidate({
      source_kind: "t3_code",
      source_path: "/t3/state.sqlite",
      source_display_hint: "state.sqlite",
      source_session_key: "t2",
      title: "Deep thread",
      cwd_hint: "/w",
      modified_at_ms: 25,
    });
    const { callsOf } = await mountPanel(
      {
        "import.discover": (params) =>
          (params as { source_kinds?: string[] }).source_kinds
            ? { candidates: [{ ...candidates[3], title: "Old thread renamed" }, extra] }
            : { candidates },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    await settle();
    expect(callsOf("import.discover")).toEqual([{}, { source_kinds: ["t3_code"] }]);
    expect(screen.getByRole("button", { name: /^T3 Code\d+$/ }).textContent).toBe("T3 Code2");
    expect(candidateButton(/Deep thread/)).toBeDefined();
    expect(candidateButton(/Old thread renamed/)).toBeDefined();
    expect(candidateButton(/Fix login bug/)).toBeUndefined();

    fireEvent.click(screen.getByRole("button", { name: /^すべて\d+$/ }));
    expect(screen.getByRole("button", { name: /^すべて\d+$/ }).textContent).toBe("すべて5");
    expect([...document.querySelectorAll(".rpwa-candidate strong")].map((el) => el.textContent)).toEqual(["Fix login bug", "Deep thread", "Refactor parser", "No folder chat", "Old thread renamed"]);

    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    await settle();
    expect(callsOf("import.discover")).toHaveLength(2);
  });

  it("個別再探索の結果がローカルで引き継ぎ済みにした候補を未引継ぎへ戻さない", async () => {
    await mountPanel(
      {
        "import.discover": (params) =>
          (params as { source_kinds?: string[] }).source_kinds ? { candidates: [candidates[0]] } : { candidates },
        "import.execute": (params) => executeResult(params as ImportExecuteParams),
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "「Fix login bug」をこのまま引き継ぐ" }));
    await settle();
    fireEvent.click(screen.getByRole("button", { name: /^Claude Code\d+$/ }));
    await settle();
    const row = rowOf(/Fix login bug/);
    expect(within(row).getByText("引き継ぎ済み")).toBeTruthy();
    expect(within(row).getByRole("button", { name: "「Fix login bug」を開く" })).toBeTruthy();
  });

  it("ツールチップを高速に切り替えると、遅れて届いた古い個別探索の応答と失敗を破棄し、次回選択で再探索する", async () => {
    const pending = new Map<string, ReturnType<typeof deferred<{ candidates: ImportCandidateSummary[] }>>>();
    const { callsOf } = await mountPanel(
      {
        "import.discover": (params) => {
          const kinds = (params as { source_kinds?: string[] }).source_kinds;
          if (!kinds) return { candidates };
          const d = deferred<{ candidates: ImportCandidateSummary[] }>();
          pending.set(kinds[0], d);
          return d.promise;
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    fireEvent.click(screen.getByRole("button", { name: /^Cursor\d+$/ }));
    await act(async () => {
      pending.get("cursor")!.resolve({
        candidates: [
          candidate({
            source_kind: "cursor",
            source_path: "/db/state.vscdb",
            source_session_key: "c3",
            title: "Late cursor chat",
            modified_at_ms: 5,
          }),
        ],
      });
    });
    await settle();
    expect(candidateButton(/Late cursor chat/)).toBeDefined();
    await act(async () => {
      pending.get("t3_code")!.reject(new Error("stale discover failure"));
    });
    await settle();
    expect(screen.getByRole("button", { name: /^Cursor\d+$/ }).getAttribute("aria-pressed")).toBe("true");
    expect(screen.queryByText(/stale discover failure/)).toBeNull();
    expect(screen.getByRole("button", { name: /^T3 Code\d+$/ }).textContent).toBe("T3 Code1");

    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    await settle();
    expect(callsOf("import.discover")).toEqual([
      {},
      { source_kinds: ["t3_code"] },
      { source_kinds: ["cursor"] },
      { source_kinds: ["t3_code"] },
    ]);
  });

  it("探索パスで再検出すると取得済みツールをリセットし、次のチップ選択で custom_path 付きで再探索する", async () => {
    const stale = deferred<{ candidates: ImportCandidateSummary[] }>();
    let first = true;
    const { callsOf } = await mountPanel(
      {
        "import.discover": (params) => {
          const p = params as { source_kinds?: string[]; custom_path?: string };
          if (p.source_kinds && first) {
            first = false;
            return stale.promise;
          }
          return { candidates: p.custom_path ? [candidates[3]] : candidates };
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    fireEvent.change(screen.getByLabelText("探索パス"), { target: { value: " /exports " } });
    fireEvent.click(screen.getByRole("button", { name: "再検出" }));
    await settle();
    await act(async () => {
      stale.resolve({ candidates: [candidate({ source_kind: "t3_code", source_session_key: "old-scope", title: "Old scope thread" })] });
    });
    await settle();
    expect(candidateButton(/Old scope thread/)).toBeUndefined();

    fireEvent.click(screen.getByRole("button", { name: /^すべて\d+$/ }));
    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    await settle();
    expect(callsOf("import.discover")).toEqual([
      {},
      { source_kinds: ["t3_code"] },
      { custom_path: "/exports" },
      { source_kinds: ["t3_code"], custom_path: "/exports" },
    ]);
  });

  it("チップ A → B → A を高速に往復すると A を再探索し、B の遅延失敗を A の画面へ出さない", async () => {
    const pending: ReturnType<typeof deferred<{ candidates: ImportCandidateSummary[] }>>[] = [];
    const { callsOf } = await mountPanel(
      {
        "import.discover": (params) => {
          if (!(params as { source_kinds?: string[] }).source_kinds) return { candidates };
          const d = deferred<{ candidates: ImportCandidateSummary[] }>();
          pending.push(d);
          return d.promise;
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    fireEvent.click(screen.getByRole("button", { name: /^Cursor\d+$/ }));
    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    expect(callsOf("import.discover")).toEqual([
      {},
      { source_kinds: ["t3_code"] },
      { source_kinds: ["cursor"] },
      { source_kinds: ["t3_code"] },
    ]);
    const thread = (title: string, key: string) =>
      candidate({ source_kind: "t3_code", source_path: "/t3/state.sqlite", source_session_key: key, title, modified_at_ms: 1 });
    await act(async () => {
      pending[2].resolve({ candidates: [thread("Fresh thread", "t9")] });
      pending[1].reject(new Error("late cursor failure"));
      pending[0].resolve({ candidates: [thread("Stale thread", "t8")] });
    });
    await settle();
    expect(screen.getByRole("button", { name: /^T3 Code\d+$/ }).getAttribute("aria-pressed")).toBe("true");
    expect(candidateButton(/Fresh thread/)).toBeDefined();
    expect(candidateButton(/Stale thread/)).toBeUndefined();
    expect(screen.queryByText(/late cursor failure/)).toBeNull();
  });

  it("チップの個別探索が失敗した後に「すべて」や取得済みチップへ切り替えると失敗通知を消す", async () => {
    const { callsOf } = await mountPanel(
      {
        "import.discover": (params) => {
          const kinds = (params as { source_kinds?: string[] }).source_kinds;
          if (kinds?.[0] === "t3_code") throw new Error("t3 discover failure");
          return { candidates };
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /^Cursor\d+$/ }));
    await settle();
    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    await settle();
    expect(screen.getByText(/t3 discover failure/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /^すべて\d+$/ }));
    expect(screen.queryByText(/t3 discover failure/)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    await settle();
    expect(screen.getByText(/t3 discover failure/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: /^Cursor\d+$/ }));
    expect(screen.queryByText(/t3 discover failure/)).toBeNull();
    expect(callsOf("import.discover")).toEqual([
      {},
      { source_kinds: ["cursor"] },
      { source_kinds: ["t3_code"] },
      { source_kinds: ["t3_code"] },
    ]);
  });

  it("フォルダ指定で引き継いだ候補は、WS 名を欠く引き継ぎ済みの再探索応答でも割当先 WS バッジを保つ", async () => {
    await mountPanel(
      {
        "import.discover": (params) =>
          (params as { source_kinds?: string[] }).source_kinds
            ? { candidates: [{ ...candidates[2], already_imported: true, existing_session_id: "s-c2" }] }
            : { candidates },
        "import.preview": () => ({ ...preview, source_kind: "cursor", source_session_key: "c2", title: "No folder chat" }),
        "import.execute": (params) => executeResult(params as ImportExecuteParams),
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "「No folder chat」をこのまま引き継ぐ" }));
    await settle();
    fireEvent.change(screen.getByLabelText("プロジェクトフォルダ"), { target: { value: "/projects/rescued" } });
    fireEvent.click(screen.getByRole("button", { name: "このまま引き継ぐ" }));
    await settle();
    expect(within(rowOf(/No folder chat/)).getByText("既存WSに自動割当: rescued")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: /^Cursor\d+$/ }));
    await settle();
    const row = rowOf(/No folder chat/);
    expect(within(row).getByText("引き継ぎ済み")).toBeTruthy();
    expect(within(row).getByText("既存WSに自動割当: rescued")).toBeTruthy();
    expect(within(row).queryByText("フォルダ指定が必要")).toBeNull();
  });

  it.each(["resolve", "reject"] as const)("モーダルを閉じた後に個別探索が遅れて %s しても安全に破棄する", async (outcome) => {
    const late = deferred<{ candidates: ImportCandidateSummary[] }>();
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    const { view } = await mountPanel(
      {
        "import.discover": (params) =>
          (params as { source_kinds?: string[] }).source_kinds ? late.promise : { candidates },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /^T3 Code\d+$/ }));
    view.unmount();
    await act(async () => {
      if (outcome === "resolve") late.resolve({ candidates: [candidate({ source_kind: "t3_code", title: "Late thread" })] });
      else late.reject(new Error("late failure"));
    });
    await settle();
    expect(consoleError).not.toHaveBeenCalled();
    consoleError.mockRestore();
  });

  it("モーダル内で開いたフォルダブラウザの Escape は下層の SessionImportModal を閉じない", async () => {
    const onClose = vi.fn();
    await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "fs.browse_local": () => ({ current_path: "/w", parent_path: "/", entries: [], truncated: false, quick_roots: [] }),
      },
      <SessionImportModal onClose={onClose} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "探索パスを参照" }));
    await screen.findByRole("dialog", { name: "フォルダを選択" });
    await settle();
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "フォルダを選択" })).toBeNull();
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "他のツールの会話を引き継ぐ" })).toBeTruthy();
  });
});
