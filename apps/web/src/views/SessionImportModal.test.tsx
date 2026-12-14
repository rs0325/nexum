import type { DriverDescriptor, ImportCandidateSummary, ImportPreviewResult, SessionSummary } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { deferred, mountPanel, settle } from "../panels/remoteTestSupport";
import SessionImportModal from "./SessionImportModal";

const candidates: ImportCandidateSummary[] = [
  {
    source_kind: "claude_code",
    source_path: "/home/dev/.claude/projects/a.jsonl",
    source_display_hint: "~/.claude/projects/a.jsonl",
    source_session_key: "k1",
    title: "Fix login bug",
    matched_workspace_id: "w1",
    workspace_will_be_created: false,
    file_size_bytes: 2048,
    already_imported: false,
    native_resume_available: true,
    native_resume_driver_id: "claude-cli",
  },
  {
    source_kind: "t3_code",
    source_path: "/exports/thread.json",
    source_display_hint: "thread.json",
    source_session_key: "k2",
    workspace_will_be_created: false,
    file_size_bytes: 100,
    already_imported: true,
    native_resume_available: false,
  },
];

const preview: ImportPreviewResult = {
  source_kind: "claude_code",
  source_path: candidates[0].source_path,
  source_session_key: "k1",
  title: "Fix login bug",
  workspace_will_be_created: false,
  turn_count: 2,
  message_count: 4,
  event_count: 6,
  skipped_lines: 0,
  native_resume_available: true,
  native_resume_driver_id: "claude-cli",
  first_messages: [{ role: "user", excerpt: "login fails on Safari" }],
  last_messages: [{ role: "assistant", excerpt: "fixed cookie flags" }],
};

const imported: SessionSummary = {
  session_id: "s-imported",
  workspace_id: "w1",
  driver_id: "claude-cli",
  title: "Fix login bug",
  status: "idle",
  target: { kind: "local", working_dir: "/w" },
  created_at_ms: 1,
  updated_at_ms: 2,
};

const driver = (id: string, name: string): DriverDescriptor => ({
  driver_id: id,
  display_name: name,
  capabilities: {
    supports_streaming: true,
    supports_native_resume: false,
    supports_fork_session: false,
    supports_cancel: true,
    supports_remote_target: false,
    auth_layer: "mock",
  },
  availability: { available: true },
});

describe("SessionImportModal", () => {
  afterEach(cleanup);

  it("5 ソースを自動検出し、プレビュー → 取り込み → 別ドライバーへのフォーク開始まで進める", async () => {
    const onOpenSession = vi.fn();
    const { callsOf, store } = await mountPanel(
      {
        "driver.list": () => ({ drivers: [driver("acp:codex", "Codex"), driver("mock", "Mock")] }),
        "import.discover": () => ({ candidates }),
        "import.preview": () => preview,
        "import.execute": () => ({ import_record: {}, session: imported }),
        "session.fork": () => ({ ...imported, session_id: "s-fork", driver_id: "acp:codex", parent_session_id: "s-imported" }),
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );

    expect(callsOf("import.discover")).toEqual([
      { source_kinds: ["codex", "gemini_cli", "opencode", "claude_code", "t3_code"] },
    ]);
    for (const label of ["Codex", "Gemini CLI", "OpenCode", "Claude Code", "T3 Code"]) {
      expect((screen.getByRole("checkbox", { name: label }) as HTMLInputElement).checked).toBe(true);
    }
    expect(screen.getByText("thread.json")).toBeTruthy();
    expect(screen.getByText("取り込み済み")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: /Fix login bug/ }));
    await screen.findByText("2 ターン・4 メッセージ");
    expect(callsOf("import.preview")).toEqual([{ source_kind: "claude_code", source_path: candidates[0].source_path }]);
    expect(screen.getByText("ネイティブ再開可 (claude-cli)")).toBeTruthy();
    expect(screen.getByText("login fails on Safari")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "取り込む" }));
    await screen.findByText("「Fix login bug」を取り込みました。");
    expect(callsOf("import.execute")).toEqual([
      { workspace_id: "w1", source_kind: "claude_code", source_path: candidates[0].source_path, bind_native_resume: true },
    ]);
    expect(store.getState().sessions["s-imported"]).toEqual(imported);

    expect((screen.getByLabelText("引き継ぐセッション") as HTMLSelectElement).value).toBe("s-imported");
    fireEvent.change(screen.getByLabelText("引き継ぎ先ドライバー"), { target: { value: "acp:codex" } });
    fireEvent.click(screen.getByRole("button", { name: "フォークを開始" }));
    await settle();
    expect(callsOf("session.fork")).toEqual([{ source_session_id: "s-imported", target_driver_id: "acp:codex" }]);
    expect(onOpenSession).toHaveBeenCalledWith("w1", "s-fork");
  });

  it("取り込み元の絞り込みと任意パスで再検出し、ネイティブ再開の紐付けを外して取り込める", async () => {
    const { callsOf } = await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.preview": () => preview,
        "import.execute": () => ({ import_record: {}, session: imported }),
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("checkbox", { name: "Codex" }));
    fireEvent.change(screen.getByLabelText(/探索パス/), { target: { value: "/mnt/logs" } });
    fireEvent.click(screen.getByRole("button", { name: "検出" }));
    await settle();
    expect(callsOf("import.discover")[1]).toEqual({
      source_kinds: ["gemini_cli", "opencode", "claude_code", "t3_code"],
      custom_path: "/mnt/logs",
    });

    fireEvent.click(screen.getByRole("button", { name: /Fix login bug/ }));
    await screen.findByText("2 ターン・4 メッセージ");
    fireEvent.click(screen.getByRole("checkbox", { name: "元エージェントのネイティブ再開を紐付ける" }));
    fireEvent.click(screen.getByRole("button", { name: "取り込む" }));
    await settle();
    expect(callsOf("import.execute")[0]).toMatchObject({ bind_native_resume: false });
  });

  it("候補を高速に切り替えると、遅れて届いた古いプレビュー応答を破棄して最新の選択だけを表示する", async () => {
    const pending = new Map<string, ReturnType<typeof deferred<ImportPreviewResult>>>();
    await mountPanel(
      {
        "import.discover": () => ({ candidates }),
        "import.preview": (params) => {
          const d = deferred<ImportPreviewResult>();
          pending.set((params as { source_path: string }).source_path, d);
          return d.promise;
        },
      },
      <SessionImportModal onClose={() => {}} onOpenSession={() => {}} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /Fix login bug/ }));
    fireEvent.click(screen.getByRole("button", { name: /thread\.json/ }));
    await act(async () => {
      pending.get(candidates[1].source_path)!.resolve({ ...preview, source_kind: "t3_code", title: "Thread B", turn_count: 5 });
    });
    await screen.findByText("5 ターン・4 メッセージ");
    await act(async () => {
      pending.get(candidates[0].source_path)!.reject(new Error("stale failure"));
    });
    await settle();
    expect(screen.getByText("Thread B")).toBeTruthy();
    expect(screen.queryByText("2 ターン・4 メッセージ")).toBeNull();
    expect(screen.queryByText(/stale failure/)).toBeNull();
  });

  it("フォーク応答がモーダルを閉じた後に届いてもセッションを開かない", async () => {
    const fork = deferred<SessionSummary>();
    const onOpenSession = vi.fn();
    const { view } = await mountPanel(
      {
        "driver.list": () => ({ drivers: [driver("mock", "Mock")] }),
        "session.list": () => ({ sessions: [imported] }),
        "import.discover": () => ({ candidates: [] }),
        "session.fork": () => fork.promise,
      },
      <SessionImportModal onClose={() => {}} onOpenSession={onOpenSession} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "フォークを開始" }));
    view.unmount();
    await act(async () => fork.resolve({ ...imported, session_id: "s-fork" }));
    await settle();
    expect(onOpenSession).not.toHaveBeenCalled();
  });
});
