import type { NormalizedAgentEvent, PersistedSessionEvent, SessionSummary } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { resetPromptSettingsForTests, setPromptSendKeybind } from "../composer/promptSettingsStore";
import { AgentSessionPanel } from "./AgentSessionPanel";
import { mountPanel } from "./remoteTestSupport";

function session(id: string, driverId: string, overrides: Partial<SessionSummary> = {}): SessionSummary {
  return {
    session_id: id,
    workspace_id: "w1",
    driver_id: driverId,
    title: `Chat ${id}`,
    status: "idle",
    target: { kind: "local", working_dir: "/w" },
    sort_order: 0,
    project_sort_order: 0,
    created_at_ms: 1,
    updated_at_ms: 1,
    ...overrides,
  };
}

function persisted(seqId: number, event: NormalizedAgentEvent): PersistedSessionEvent {
  return { seq_id: seqId, session_id: "s1", event, created_at_ms: seqId };
}

const HISTORY = [
  persisted(1, { kind: "user_message", turn_id: "t1", content: "README を **要約** して" }),
  persisted(2, { kind: "turn_started", turn_id: "t1" }),
  persisted(3, { kind: "text_delta", turn_id: "t1", delta: "## 要約\n\n- **太字** の項目" }),
  persisted(4, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
];

const PROVIDERS = [
  {
    provider_id: "anthropic",
    display_name: "Anthropic",
    adapter_kind: "anthropic_messages",
    auth_scheme: "x_api_key",
    models: [{ model_id: "claude-opus-5-5", display_name: "Opus 5.5", context_window_tokens: 200_000, supports_reasoning: true }],
  },
];

async function mount(
  driverId: string,
  {
    overrides = {},
    events = [] as PersistedSessionEvent[],
    handlers = {} as Record<string, (params: unknown) => unknown>,
  }: {
    overrides?: Partial<SessionSummary>;
    events?: PersistedSessionEvent[];
    handlers?: Record<string, (params: unknown) => unknown>;
  } = {},
) {
  let current = session("s1", driverId, overrides);
  const mounted = await mountPanel(
    {
      "driver.list": () => ({
        drivers: [{ driver_id: "claude-cli", display_name: "Claude Code", capabilities: {}, availability: { status: "available" } }],
      }),
      "session.list": () => ({ sessions: [current] }),
      "session.events": () => ({ events, has_more: false }),
      "session.send_turn": () => ({}),
      "session.cancel_turn": () => ({}),
      "session.update": (params) => {
        const p = params as { model_override?: string; reasoning_effort?: string; update_model: boolean };
        current = {
          ...current,
          ...(p.update_model ? { model_override: p.model_override } : { reasoning_effort: p.reasoning_effort }),
        };
        return current;
      },
      "harness.list": () => ({ harnesses: [], providers: PROVIDERS }),
      "glossary.settings.get": () => ({ annotations_enabled: false }),
      "glossary.list": () => ({ entries: [] }),
      ...handlers,
    },
    <AgentSessionPanel sessionId="s1" onTitle={() => {}} />,
  );
  const prompt = screen.getByRole("textbox", { name: "プロンプト" }) as HTMLTextAreaElement;
  return { ...mounted, prompt };
}

describe("AgentSessionPanel", () => {
  afterEach(() => {
    vi.useRealTimers();
    cleanup();
    localStorage.clear();
    resetPromptSettingsForTests();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("閲覧専用アーカイブ（import:*）として引き継いだセッションは案内を表示して送信欄を無効にする", async () => {
    const { prompt } = await mount("import:cursor");
    expect(screen.getByRole("note").textContent).toContain("閲覧専用で引き継がれました");
    expect(prompt.disabled).toBe(true);
  });

  it.each(["claude-cli", "acp:codex"])("実行ドライバー %s へ引き継いだセッションは案内なしで送信できる", async (driverId) => {
    const { prompt } = await mount(driverId);
    expect(screen.queryByRole("note")).toBeNull();
    expect(prompt.disabled).toBe(false);
    expect(prompt.placeholder).toBe("何でも聞いてください。@ でファイル、$ でスキル、/ でコマンド");
  });

  it("ヘッダにモデルアイコン・ドライバー表示名・実行中の稼働時間・最終出力からの経過と正確な時刻を表示する", async () => {
    const now = Date.now();
    await mount("claude-cli", {
      overrides: { status: "running", model_override: "claude-opus-5-5", last_turn_started_at_ms: now - 65_000, last_output_at_ms: now - 5_000 },
    });
    const header = document.querySelector<HTMLElement>(".agent-header")!;
    expect(header.querySelector("svg")).toBeTruthy();
    expect(header.textContent).toContain("Claude Code · claude-opus-5-5");
    expect(header.querySelector('[data-timing="running"]')!.textContent).toMatch(/^実行中 01:0\d$/);
    const lastOutput = header.querySelector<HTMLElement>('[data-timing="last-output"]')!;
    expect(lastOutput.textContent).toMatch(/^最終出力 00:0\d前$/);
    expect(lastOutput.title).toContain("最終出力: ");
  });

  it("アシスタントの本文を既定でリッチプレビューし、生テキストへ切り替えられる", async () => {
    await mount("claude-cli", { events: HISTORY });
    const assistant = await waitFor(() => document.querySelector<HTMLElement>('[data-role="assistant"]')!);
    expect(within(assistant).getByRole("heading", { name: "要約" })).toBeTruthy();
    expect(assistant.querySelector("strong")!.textContent).toBe("太字");
    fireEvent.click(within(assistant).getByRole("button", { name: "生テキスト" }));
    expect(assistant.querySelector(".rm-raw-pre")!.textContent).toBe("## 要約\n\n- **太字** の項目");
  });

  it("送信済みプロンプトの原文をコピーし、編集でコンポーザへ戻してフォーカスする", async () => {
    const writeText = vi.fn(async () => {});
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    const { prompt } = await mount("claude-cli", { events: HISTORY });
    const user = await waitFor(() => document.querySelector<HTMLElement>('[data-role="user"]')!);
    expect(user.querySelector(".message-body")!.textContent).toBe("README を **要約** して");

    fireEvent.click(within(user).getByRole("button", { name: "コピー" }));
    await within(user).findByText("コピーしました");
    expect(writeText).toHaveBeenCalledWith("README を **要約** して");

    fireEvent.click(within(user).getByRole("button", { name: "編集（再送信）" }));
    expect(prompt.value).toBe("README を **要約** して");
    expect(document.activeElement).toBe(prompt);
  });

  it("Enter 送信設定では Enter で送り、Shift+Enter・IME 変換中の Enter では送らない", async () => {
    const { prompt, callsOf } = await mount("claude-cli");
    fireEvent.change(prompt, { target: { value: "こんにちは" } });
    fireEvent.keyDown(prompt, { key: "Enter", shiftKey: true });
    fireEvent.keyDown(prompt, { key: "Enter", isComposing: true });
    fireEvent.keyDown(prompt, { key: "Enter", keyCode: 229 });
    expect(callsOf("session.send_turn")).toEqual([]);

    fireEvent.keyDown(prompt, { key: "Enter" });
    await waitFor(() => expect(callsOf("session.send_turn")).toEqual([{ session_id: "s1", prompt: "こんにちは" }]));
    await waitFor(() => expect(prompt.value).toBe(""));
  });

  it("Ctrl/Cmd+Enter 送信設定では Enter は改行のまま、修飾キー付きでだけ送る", async () => {
    setPromptSendKeybind("mod_enter");
    const { prompt, callsOf } = await mount("claude-cli", { overrides: { reasoning_effort: "high" } });
    expect(screen.getByText("Ctrl/Cmd+Enter で送信")).toBeTruthy();
    fireEvent.change(prompt, { target: { value: "続けて" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    expect(callsOf("session.send_turn")).toEqual([]);
    fireEvent.keyDown(prompt, { key: "Enter", metaKey: true });
    await waitFor(() =>
      expect(callsOf("session.send_turn")).toEqual([{ session_id: "s1", prompt: "続けて", reasoning_effort: "high" }]),
    );
  });

  it("推論中の送信は待機キューへ積み、正常完了で先頭を自動送信し、エラー後は再開を待つ", async () => {
    const { prompt, callsOf, emit, store } = await mount("claude-cli", { overrides: { status: "running" } });
    for (const text of ["一つ目", "二つ目"]) {
      fireEvent.change(prompt, { target: { value: text } });
      fireEvent.keyDown(prompt, { key: "Enter" });
    }
    expect(prompt.value).toBe("");
    const bar = screen.getByRole("region", { name: "待機キュー (2)" });
    expect(within(bar).getByText("一つ目")).toBeTruthy();
    expect(callsOf("session.send_turn")).toEqual([]);

    emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } });
    await waitFor(() => expect(callsOf("session.send_turn")).toEqual([{ session_id: "s1", prompt: "一つ目" }]));
    await waitFor(() => expect(store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["二つ目"]));

    emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_finished", turn_id: "t2", stop_reason: "error" } });
    expect(callsOf("session.send_turn")).toHaveLength(1);
    act(() => store.onEnvelope({ seq_id: 50, timestamp_ms: 50, event: { type: "session_updated", session: session("s1", "claude-cli") } }));
    fireEvent.click(await screen.findByRole("button", { name: "再開して送信" }));
    await waitFor(() => expect(callsOf("session.send_turn")).toHaveLength(2));
    expect(callsOf("session.send_turn")[1]).toEqual({ session_id: "s1", prompt: "二つ目" });
  });

  it("「今すぐ反映」は現行ターンを停止してから待機プロンプトを即時送信し、編集・取消もできる", async () => {
    const { prompt, calls, emit, store } = await mount("claude-cli", {
      overrides: { status: "running" },
      handlers: {
        "session.cancel_turn": () => {
          setTimeout(() =>
            emit({ type: "session_updated", session: session("s1", "claude-cli", { status: "idle" }) }),
          );
          return {};
        },
      },
    });
    for (const text of ["割り込み", "編集する", "取り消す"]) {
      fireEvent.change(prompt, { target: { value: text } });
      fireEvent.keyDown(prompt, { key: "Enter" });
    }
    const items = () => [...document.querySelectorAll<HTMLElement>("[data-queue-item-id]")];
    fireEvent.click(within(items()[2]).getByRole("button", { name: "取消" }));
    fireEvent.click(within(items()[1]).getByRole("button", { name: "編集" }));
    expect(prompt.value).toBe("編集する");
    expect(items()).toHaveLength(1);

    fireEvent.click(within(items()[0]).getByRole("button", { name: "今すぐ反映" }));
    await waitFor(() =>
      expect(calls.filter((c) => c.method.startsWith("session.") && c.method !== "session.list").map((c) => c.method)).toEqual([
        "session.events",
        "session.cancel_turn",
        "session.send_turn",
      ]),
    );
    expect(calls.find((c) => c.method === "session.send_turn")!.params).toEqual({ session_id: "s1", prompt: "割り込み" });
    await waitFor(() => expect(store.getState().queuedPrompts.s1).toBeUndefined());
  });

  it("「今すぐ反映」は現行ターンが停止しないままタイムアウトしたら待機プロンプトを送信しない", async () => {
    const { prompt, callsOf, store } = await mount("claude-cli", { overrides: { status: "running" } });
    fireEvent.change(prompt, { target: { value: "割り込み" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    vi.useFakeTimers({ shouldAdvanceTime: true });
    fireEvent.click(screen.getByRole("button", { name: "今すぐ反映" }));
    await waitFor(() => expect(callsOf("session.cancel_turn")).toHaveLength(1));
    await act(() => vi.advanceTimersByTimeAsync(5000));
    expect((await screen.findByRole("alert")).textContent).toContain("現行ターンが停止しなかった");
    expect(callsOf("session.send_turn")).toEqual([]);
    expect(store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["割り込み"]);
  });

  it("「今すぐ反映」がキャンセル・送信に失敗しても一時停止中の待機キューを再開しない", async () => {
    let cancelAttempts = 0;
    const { prompt, callsOf, emit } = await mount("claude-cli", {
      overrides: { status: "running" },
      handlers: {
        "session.cancel_turn": () => {
          cancelAttempts++;
          if (cancelAttempts === 1) throw new Error("cancel failed");
          setTimeout(() => emit({ type: "session_updated", session: session("s1", "claude-cli", { status: "idle" }) }));
          return {};
        },
        "session.send_turn": () => {
          throw new Error("send failed");
        },
      },
    });
    fireEvent.change(prompt, { target: { value: "割り込み" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_finished", turn_id: "t1", stop_reason: "error" } });
    await screen.findByRole("button", { name: "再開して送信" });

    fireEvent.click(screen.getByRole("button", { name: "今すぐ反映" }));
    expect((await screen.findByRole("alert")).textContent).toContain("cancel failed");
    expect(screen.getByRole("button", { name: "再開して送信" })).toBeTruthy();

    await waitFor(() => expect((screen.getByRole("button", { name: "今すぐ反映" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(screen.getByRole("button", { name: "今すぐ反映" }));
    await waitFor(() => expect(callsOf("session.send_turn")).toHaveLength(1));
    expect((await screen.findByRole("alert")).textContent).toContain("send failed");
    expect(screen.getByRole("button", { name: "再開して送信" })).toBeTruthy();
  });

  it("正常完了後の自動送信中は待機キューの編集・取消・今すぐ反映をロックする", async () => {
    let release!: () => void;
    const { prompt, callsOf, emit } = await mount("claude-cli", {
      overrides: { status: "running" },
      handlers: { "session.send_turn": () => new Promise((resolve) => (release = () => resolve({}))) },
    });
    for (const text of ["一つ目", "二つ目"]) {
      fireEvent.change(prompt, { target: { value: text } });
      fireEvent.keyDown(prompt, { key: "Enter" });
    }
    emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } });
    await waitFor(() => expect(callsOf("session.send_turn")).toHaveLength(1));
    const rows = [...document.querySelectorAll<HTMLElement>("[data-queue-item-id]")];
    expect(rows).toHaveLength(2);
    for (const row of rows) {
      const buttons = within(row).getAllByRole("button") as HTMLButtonElement[];
      expect(buttons).toHaveLength(3);
      expect(buttons.every((button) => button.disabled)).toBe(true);
    }
    await act(async () => release());
    await waitFor(() => expect(document.querySelectorAll("[data-queue-item-id]")).toHaveLength(1));
    expect((screen.getByRole("button", { name: "今すぐ反映" }) as HTMLButtonElement).disabled).toBe(false);
  });

  it("下書き入力中にモデルピッカーでカスタムモデル ID を適用しても送信しない", async () => {
    const { prompt, callsOf } = await mount("claude-cli");
    fireEvent.change(prompt, { target: { value: "まだ送らない" } });
    fireEvent.click(screen.getByRole("button", { name: "モデル" }));
    fireEvent.change(await screen.findByRole("textbox", { name: "カスタムモデル ID" }), { target: { value: "my-model" } });
    fireEvent.click(screen.getByRole("button", { name: "適用" }));
    await waitFor(() => expect(callsOf("session.update")[0]).toMatchObject({ update_model: true, model_override: "my-model" }));
    expect(callsOf("session.send_turn")).toEqual([]);
    expect(prompt.value).toBe("まだ送らない");
  });

  it("用語ポップオーバーへプロジェクト・セッションを渡し、スコープ選択と調査要求に反映する", async () => {
    const explain = vi.fn(() => ({
      term: "DRP",
      term_key: "DRP",
      summary: "災害復旧計画",
      category: "architecture",
      driver_id: "mock",
      cached: false,
      duration_ms: 1,
    }));
    await mount("claude-cli", {
      overrides: { project_id: "p1" },
      events: [
        persisted(1, { kind: "user_message", turn_id: "t1", content: "手順は？" }),
        persisted(2, { kind: "turn_started", turn_id: "t1" }),
        persisted(3, { kind: "text_delta", turn_id: "t1", delta: "DRP の手順を確認する" }),
        persisted(4, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
      ],
      handlers: {
        "glossary.settings.get": () => ({
          annotations_enabled: true,
          highlight_unknown_acronyms: true,
          auto_extract_conversation: true,
          agent_enabled: true,
          driver_id: "mock",
          auto_cache: false,
          max_context_chars: 80,
          timeout_secs: 25,
          updated_at_ms: 1,
        }),
        "glossary.explain": explain,
      },
    });
    const term = await waitFor(() => {
      const found = [...document.querySelectorAll<HTMLElement>(".nx-glossary-term")].find((el) => el.textContent === "DRP");
      expect(found).toBeTruthy();
      return found!;
    });
    fireEvent.click(term);
    const dialog = await screen.findByRole("dialog", { name: "用語「DRP」の解説" });
    fireEvent.click(within(dialog).getByRole("button", { name: "専用エージェントで詳しく調べる" }));
    await waitFor(() => expect(explain).toHaveBeenCalledTimes(1));
    expect((explain.mock.calls[0] as unknown[])[0]).toMatchObject({ workspace_id: "w1", project_id: "p1", session_id: "s1", term: "DRP" });

    fireEvent.click(await within(dialog).findByRole("button", { name: "辞書に保存 / 編集" }));
    expect(dialog.querySelector<HTMLOptionElement>('option[value="session"]')!.disabled).toBe(false);
    expect(dialog.querySelector<HTMLOptionElement>('option[value="project"]')!.disabled).toBe(false);
  });

  it("閲覧専用セッションでは送信済みプロンプトの編集（再送信）を無効にする", async () => {
    await mount("import:cursor", { events: HISTORY });
    const user = await waitFor(() => document.querySelector<HTMLElement>('[data-role="user"]')!);
    expect((within(user).getByRole("button", { name: "編集（再送信）" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("サイズ超過と同時に追加したファイルのステージングで超過エラーを消さず、ステージング失敗も表示する", async () => {
    const { callsOf } = await mount("claude-cli", {
      handlers: {
        "session.stage_attachment": () => {
          throw new Error("disk full");
        },
      },
    });
    const big = new File(["x"], "huge.bin");
    Object.defineProperty(big, "size", { value: 11 * 1024 * 1024 });
    const small = new File(["memo"], "notes.txt", { type: "text/plain" });
    fireEvent.change(screen.getByLabelText("ファイルを添付", { selector: "input" }), { target: { files: [big, small] } });
    expect(screen.getByRole("alert").textContent).toContain("huge.bin");
    await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(1));
    await waitFor(() => expect(screen.getByRole("alert").textContent).toBe("添付できませんでした（notes.txt）: disk full"));
  });

  it("ファイル添付とクリップボード画像をステージングし、送信に添付して成功時に添付を空にする", async () => {
    const { prompt, callsOf } = await mount("claude-cli", {
      handlers: {
        "session.stage_attachment": (params) => {
          const p = params as { file_name: string };
          return {
            attachment_id: `att-${p.file_name}`,
            kind: p.file_name.endsWith(".png") ? "image" : "text_file",
            display_name: p.file_name,
            staged_path: `/data/${p.file_name}`,
            byte_length: 4,
          };
        },
      },
    });
    vi.stubGlobal("URL", Object.assign(URL, { createObjectURL: vi.fn(() => "blob:x"), revokeObjectURL: vi.fn() }));
    const input = screen.getByLabelText("ファイルを添付", { selector: "input" }) as HTMLInputElement;
    fireEvent.change(input, { target: { files: [new File(["memo"], "notes.txt", { type: "text/plain" })] } });
    const image = new File([new Uint8Array([137, 80, 78, 71])], "shot.png", { type: "image/png" });
    fireEvent.paste(prompt, {
      clipboardData: { items: [{ kind: "file", type: "image/png", getAsFile: () => image }], files: [] },
    });
    await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(2));
    expect(callsOf("session.stage_attachment")[0]).toMatchObject({ session_id: "s1", file_name: "notes.txt", mime_type: "text/plain" });
    expect(screen.getByText("notes.txt")).toBeTruthy();

    fireEvent.change(prompt, { target: { value: "見て" } });
    await waitFor(() => expect((screen.getByRole("button", { name: "送信" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(screen.getByRole("button", { name: "送信" }));
    await waitFor(() =>
      expect(callsOf("session.send_turn")).toEqual([
        {
          session_id: "s1",
          prompt: "見て",
          attachments: [
            { source: "staged", attachment_id: "att-notes.txt" },
            { source: "staged", attachment_id: "att-shot.png" },
          ],
        },
      ]),
    );
    await waitFor(() => expect(screen.queryByText("notes.txt")).toBeNull());
  });

  it("10 MiB を超えるファイルはステージングせず理由を表示する", async () => {
    const { callsOf } = await mount("claude-cli");
    const big = new File(["x"], "huge.bin");
    Object.defineProperty(big, "size", { value: 11 * 1024 * 1024 });
    fireEvent.change(screen.getByLabelText("ファイルを添付", { selector: "input" }), { target: { files: [big] } });
    expect(screen.getByRole("alert").textContent).toContain("huge.bin");
    expect(callsOf("session.stage_attachment")).toEqual([]);
  });

  it("音声入力に未対応の環境ではボタンを無効にして理由を示す", async () => {
    await mount("claude-cli");
    const voice = screen.getByRole("button", { name: "この環境では音声入力を利用できません" }) as HTMLButtonElement;
    expect(voice.disabled).toBe(true);
  });

  it("@ でワークスペースのファイルを補完し、選択するとカーソル位置へ差し込む", async () => {
    const { prompt, callsOf } = await mount("claude-cli", {
      handlers: { "workspace.search_files": () => ({ files: [{ relative_path: "src/main.rs", is_dir: false }], truncated: false }) },
    });
    fireEvent.change(prompt, { target: { value: "見て @ma", selectionStart: 7 } });
    const option = await screen.findByText("src/main.rs");
    expect(callsOf("workspace.search_files")).toEqual([{ workspace_id: "w1", query: "ma", limit: 20 }]);
    fireEvent.mouseDown(option);
    fireEvent.click(option);
    await waitFor(() => expect(prompt.value).toBe("見て @src/main.rs "));
  });

  it("モデルピッカーでモデルと推論レベルを選ぶと session.update で保存する", async () => {
    const { callsOf } = await mount("claude-cli");
    await waitFor(() => expect(callsOf("harness.list")).toEqual([{ workspace_id: "w1" }]));
    fireEvent.click(screen.getByRole("button", { name: "モデル" }));
    fireEvent.click(await screen.findByRole("option", { name: /Opus 5.5/ }));
    await waitFor(() =>
      expect(callsOf("session.update")[0]).toMatchObject({ session_id: "s1", update_model: true, model_override: "claude-opus-5-5" }),
    );
  });
});
