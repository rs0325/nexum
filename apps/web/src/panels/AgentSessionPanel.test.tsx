import { useState } from "react";
import type {
  NormalizedAgentEvent,
  PersistedSessionEvent,
  ProviderConnectionView,
  SessionSummary,
  WsServerEnvelope,
} from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { getPromptSettings, resetPromptSettingsForTests } from "../composer/promptSettingsStore";
import { resetAttachmentDraftStoreForTests } from "../composer/attachmentDraftStore";
import {
  applyAgentEvent,
  emptyTimeline,
  latestContextUsage,
  type AssistantTurnPart,
  type SessionTimeline,
  type ToolCallView,
} from "../core-store";
import i18n from "../i18n";
import { reloadKeybindsForTests, setKeybind, type KeyCombo } from "../keybindings/keybindStore";
import { DaemonRpcError } from "../daemon-client/http";
import type { PaneActions, SessionShellActions } from "../views/dockTypes";
import {
  AgentSessionPanel,
  groupTurnParts,
  resetSessionScrollSnapshotsForTests,
  resolveLinkScopeForPath,
  summarizeArguments,
  type SessionRecoveryShellActions,
  WorkProgressGroup,
} from "./AgentSessionPanel";
import { deferred, mountPanel } from "./remoteTestSupport";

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

function connection(
  providerId: string,
  driverId: string,
  models: string[],
  overrides: Partial<ProviderConnectionView> = {},
): ProviderConnectionView {
  return {
    provider_id: providerId,
    driver_id: driverId,
    kind: driverId === "nexum-harness" ? "api_key" : "plan_cli",
    auth_layer: driverId === "nexum-harness" ? "api_key_or_iam" : "plan_cli",
    default_display_name: providerId,
    display_name: providerId,
    enabled: true,
    usable: true,
    installed: true,
    update_supported: false,
    usage_access_enabled: false,
    has_api_key: false,
    auth_status: { status: "authenticated" },
    // Rust 正本どおり、利用不可のプロバイダーはモデルを返さない。
    available_models: (overrides.usable === false ? [] : models).map((name) => ({
      model_id: `${driverId === "claude-cli" ? "claude-" : ""}${name.toLowerCase().replace(/[\s.]+/g, "-")}`,
      display_name: name,
      provider_id: providerId,
      driver_id: driverId,
      supports_reasoning: true,
      is_default: false,
      source: "preset",
    })),
    checked_at_ms: 1,
    ...overrides,
  };
}

const CONNECTIONS = [
  connection("claude-cli", "claude-cli", ["Opus 5.5", "Sonnet 5.5"]),
  connection("acp:codex", "acp:codex", ["GPT Codex"]),
  connection("anthropic", "nexum-harness", ["Harness Claude"], { has_api_key: true }),
  connection("openai", "nexum-harness", ["Harness GPT"], { usable: false, auth_status: { status: "unauthenticated", hint: "キー未設定" } }),
  connection("bedrock", "nexum-harness", ["Bedrock Claude"], { kind: "cloud_iam", usable: false }),
  connection("vertex", "nexum-harness", ["Vertex Gemini"], { kind: "cloud_iam", enabled: false, usable: false }),
  connection("openrouter", "nexum-harness", ["Router Model"], { usable: false }),
  connection("ollama", "nexum-harness", ["Llama Local"], { kind: "local", usable: false }),
];

const modelTrigger = () => document.querySelector<HTMLButtonElement>(".nx-model-picker-trigger")!;
const modelNames = () => screen.queryAllByRole("option").map((option) => option.querySelector(".nx-mp-model-name")?.textContent);

async function mount(
  driverId: string,
  {
    overrides = {},
    events = [] as PersistedSessionEvent[],
    handlers = {} as Record<string, (params: unknown) => unknown>,
    paneActions,
    shellActions,
  }: {
    overrides?: Partial<SessionSummary>;
    events?: PersistedSessionEvent[];
    handlers?: Record<string, (params: unknown) => unknown>;
    paneActions?: PaneActions;
    shellActions?: SessionRecoveryShellActions;
  } = {},
) {
  let current = session("s1", driverId, overrides);
  const mounted = await mountPanel(
    {
      "driver.list": () => ({
        drivers: [{ driver_id: "claude-cli", display_name: "Claude Code", capabilities: {}, availability: { available: true } }],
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
      "provider.connections.list": () => ({ providers: CONNECTIONS, checked_at_ms: 1 }),
      "glossary.settings.get": () => ({ annotations_enabled: false }),
      "glossary.list": () => ({ entries: [] }),
      ...handlers,
    },
    <AgentSessionPanel sessionId="s1" onTitle={() => {}} paneActions={paneActions} shellActions={shellActions} />,
  );
  const prompt = screen.getByRole("textbox", { name: "プロンプト" }) as HTMLTextAreaElement;
  // Markdown ライブ編集は編集中（フォーカス中）だけ入力欄を出すため、実操作と同じく先にフォーカスする。
  act(() => prompt.focus());
  return { ...mounted, prompt };
}

function peerHandlers(remote: SessionSummary) {
  return {
    "peer_group.status": () => ({
      local_peer: { peer_id: "pc_a", display_name: "PC_A", detected_lan_urls: [], lan_listener_active: false },
      group: { group_id: "g1", name: "home", role: "owner", coordinator_url: "https://example.invalid", lan_enabled: false, created_at_ms: 1, updated_at_ms: 1 },
      members: [
        {
          peer_id: "pc_b",
          display_name: "Desk PC",
          role: "member",
          is_self: false,
          status: "online",
          workspace_count: 1,
          session_count: 1,
          drivers: [{ driver_id: "codex", display_name: "Codex CLI", capabilities: {}, availability: { available: true } }],
        },
      ],
      peer_workspaces: [],
      peer_sessions: [{ peer_id: "pc_b", peer_name: "Desk PC", session: remote }],
      peer_attentions: [],
    }),
    "session.events": () => ({ events: [], has_more: false }),
    "harness.list": () => ({ harnesses: [], providers: PROVIDERS }),
    "provider.connections.list": () => ({ providers: CONNECTIONS, checked_at_ms: 1 }),
    "glossary.settings.get": () => ({ annotations_enabled: false }),
    "glossary.list": () => ({ entries: [] }),
  };
}

describe("AgentSessionPanel", () => {
  afterEach(() => {
    vi.useRealTimers();
    cleanup();
    localStorage.clear();
    resetAttachmentDraftStoreForTests();
    resetSessionScrollSnapshotsForTests();
    resetPromptSettingsForTests();
    reloadKeybindsForTests();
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
    expect(header.textContent).toContain("Claude Code · Claude Opus 5.5");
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
    expect(document.querySelector(".message .rm-toolbar")).toBeNull();
    fireEvent.contextMenu(assistant);
    fireEvent.click(screen.getByRole("menuitem", { name: "生テキスト表示" }));
    expect(assistant.querySelector(".rm-raw-pre")!.textContent).toBe("## 要約\n\n- **太字** の項目");
  });

  it.each(["user", "assistant"])("%s の右クリックで本文のコピー、開閉、表示切替をカード単位で行う", async (role) => {
    const writeText = vi.fn(async () => {});
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    await mount("claude-cli", { events: [
      persisted(1, { kind: "user_message", turn_id: "t1", content: "# 依頼" }),
      HISTORY[1],
      persisted(3, { kind: "text_delta", turn_id: "t1", delta: "**前半**" }),
      persisted(4, { kind: "thought_delta", turn_id: "t1", delta: "作業" }),
      persisted(5, { kind: "text_delta", turn_id: "t1", delta: "## 後半" }),
      persisted(6, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
    ] });
    const user = role === "user";
    const heading = await screen.findByRole("heading", { name: user ? "依頼" : "後半" });
    const card = heading.closest<HTMLElement>(".message")!;
    const choose = (name: string) => {
      fireEvent.contextMenu(card);
      fireEvent.click(screen.getByRole("menuitem", { name }));
    };
    const parts = user ? ["# 依頼"] : ["**前半**", "## 後半"];
    choose("Markdown コピー");
    expect(writeText).toHaveBeenLastCalledWith(parts.join("\n\n"));
    choose("テキストコピー");
    expect(writeText).toHaveBeenLastCalledWith(user ? "依頼" : "前半\n\n後半");
    choose("折りたたむ");
    expect(card.dataset.collapsed).toBe("true");
    choose("展開する");
    expect(card.dataset.collapsed).toBeUndefined();
    choose("折りたたむ");
    choose("生テキスト表示");
    expect(card.dataset.collapsed).toBeUndefined();
    expect(Array.from(document.querySelectorAll(".message .rm-raw-pre"), (pre) => pre.textContent)).toEqual(parts);
    choose("プレビュー表示");
    expect(card.querySelector(".rm-heading")).toBeTruthy();
  });

  it("作業だけの出力では本文コピーを無効にする", async () => {
    await mount("claude-cli", { events: [
      HISTORY[0], HISTORY[1],
      persisted(3, { kind: "thought_delta", turn_id: "t1", delta: "検討中" }),
    ] });
    fireEvent.contextMenu(document.querySelector('[data-role="assistant"]')!);
    for (const name of ["Markdown コピー", "テキストコピー"]) {
      expect(screen.getByRole("menuitem", { name }).hasAttribute("disabled")).toBe(true);
    }
  });

  it("本文の選択操作をカード操作の前に並べ、選択解除後も元の語を登録する", async () => {
    const registerGlossaryTerm = vi.fn();
    await mount("claude-cli", {
      events: HISTORY,
      shellActions: { openFile: vi.fn(), openUrl: vi.fn(), openLocalHtml: vi.fn(), registerGlossaryTerm, openProviderSettings: vi.fn() },
    });
    const term = document.querySelector('[data-role="user"] strong')!;
    const range = document.createRange();
    range.getBoundingClientRect = () => new DOMRect(10, 10, 40, 16);
    range.selectNodeContents(term);
    const selection = window.getSelection()!;
    selection.removeAllRanges();
    selection.addRange(range);
    fireEvent.contextMenu(term);
    selection.removeAllRanges();
    const items = screen.getAllByRole("menuitem");
    expect(items.map((item) => item.textContent)).toEqual([
      "コピー", "「要約」を辞書に登録…", "生テキスト表示", "Markdown コピー", "テキストコピー", "折りたたむ",
    ]);
    expect(screen.getAllByRole("separator")).toHaveLength(2);
    fireEvent.click(items[1]);
    expect(registerGlossaryTerm).toHaveBeenCalledWith(expect.objectContaining({ term: "要約", sessionId: "s1" }));
  });

  it("長い選択はコピーだけをカード操作に追加し、入力欄では標準メニューを妨げない", async () => {
    const writeText = vi.fn(async () => {});
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    const text = "語".repeat(33);
    await mount("claude-cli", { events: [persisted(1, { kind: "user_message", turn_id: "t1", content: text })] });
    const paragraph = await screen.findByText(text);
    const input = document.createElement("textarea");
    paragraph.append(input);
    expect(fireEvent.contextMenu(input)).toBe(true);
    expect(screen.queryByRole("menu")).toBeNull();
    input.remove();
    const selection = window.getSelection()!;
    selection.selectAllChildren(paragraph);
    fireEvent.contextMenu(paragraph);
    selection.removeAllRanges();
    expect(screen.queryByRole("menuitem", { name: /辞書に登録/ })).toBeNull();
    expect(screen.getAllByRole("menuitem")).toHaveLength(5);
    fireEvent.click(screen.getByRole("menuitem", { name: "コピー" }));
    expect(writeText).toHaveBeenCalledWith(text);
  });

  it("送信済みプロンプトの原文をコピーでき、編集ボタンは表示しない", async () => {
    const writeText = vi.fn(async () => {});
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    await mount("claude-cli", { events: HISTORY });
    const user = await waitFor(() => document.querySelector<HTMLElement>('[data-role="user"]')!);
    expect(user.querySelector(".message-body strong")!.textContent).toBe("要約");
    expect(within(user).queryByRole("button", { name: /編集|edit/i })).toBeNull();

    fireEvent.click(within(user).getByRole("button", { name: "コピー" }));
    await within(user).findByText("コピーしました");
    expect(writeText).toHaveBeenCalledWith("README を **要約** して");
  });

  it("シェル操作のない SSH セッションでも添付と出力の実体パスをアイコン取得に渡さない", async () => {
    const getFileIcon = vi.fn().mockResolvedValue(null);
    vi.stubGlobal("__NEXUM_DESKTOP_SHELL__", { getFileIcon });
    await mount("claude-cli", {
      overrides: { target: {
        kind: "ssh_lease", target_id: "host", os_user: "dev", working_dir: "/work",
        lease: { lease_id: "lease", lease_epoch: 1 },
      } },
      events: [
        persisted(1, { kind: "user_message", turn_id: "t1", content: "添付", attachments: [
          { attachment_id: "a", kind: "binary_file", display_name: "a.exe", staged_path: "/work/a.exe", byte_length: 1 },
        ] }),
        HISTORY[1],
        persisted(3, { kind: "text_delta", turn_id: "t1", delta: "[出力](/work/b.exe)" }),
        HISTORY[3],
      ],
      handlers: {
        "session.stage_attachment": () => ({
          attachment_id: "c", kind: "binary_file", staged_path: "/work/c.exe", display_name: "c.exe", byte_length: 1,
        }),
      },
    });
    fireEvent.change(screen.getByLabelText("ファイルを添付", { selector: "input" }), {
      target: { files: [new File(["c"], "c.exe")] },
    });
    await waitFor(() => expect(document.querySelector(".nx-attachment-status")).toBeNull());
    await waitFor(() => {
      for (const name of ["a.exe", "b.exe", "c.exe"]) expect(getFileIcon).toHaveBeenCalledWith(name, false);
    });
    expect(getFileIcon.mock.calls.every(([path]) => !path.includes("/"))).toBe(true);
  });

  it("履歴の通常送信と途中送信で画像・動画・ファイルを表示する", async () => {
    const openFile = vi.fn();
    vi.stubGlobal("__NEXUM_DESKTOP_SHELL__", {
      platform: "windows",
      getFileIcon: async () => ({ mimeType: "image/png", dataBase64: "AQ==", width: 32, height: 32 }),
    });
    const preview = vi.fn(({ path }: { path: string }) => ({
      mime_type: path.endsWith(".png") ? "image/png" : "video/mp4", data_base64: "AQ==", byte_length: 1,
    }));
    const file = { attachment_id: "a", display_name: "a.png", staged_path: "\\\\?\\C:\\docs\\a.png", kind: "image" as const, byte_length: 1 };
    await mount("claude-cli", {
      shellActions: { openFile, openUrl: vi.fn(), openLocalHtml: vi.fn(), registerGlossaryTerm: vi.fn(), openProviderSettings: vi.fn() },
      events: [
        persisted(1, { kind: "user_message", turn_id: "t1", content: "[画像](./a.png)", attachments: [file] }),
        persisted(2, { kind: "user_message", turn_id: "t1", content: "動画", attachments: [
          { ...file, attachment_id: "b", kind: "binary_file", display_name: "b.mp4", staged_path: "./b.mp4" },
          { ...file, attachment_id: "c", kind: "text_file", display_name: "c.txt", staged_path: "./c.txt" },
        ] }),
      ],
      handlers: { "fs.preview_image": (p) => preview(p as { path: string }) },
    });
    await screen.findByAltText("a.png");
    expect(preview).toHaveBeenCalledWith(expect.objectContaining({ path: "C:\\docs\\a.png" }));
    const group = screen.getByText("c.txt").closest(".message-attachments")!;
    await waitFor(() => expect(group.querySelector("video:not([controls])")).toBeTruthy());
    expect(group.children).toHaveLength(2);
    expect(group.querySelector(".nx-attachment-size")?.textContent).toBe("1 B");
    expect(group.querySelector(".nx-attachment-remove")).toBeNull();
    expect(screen.getByRole("button", { name: "画像" }).closest(".rm-file-chip")).toBeTruthy();
    const chip = screen.getByRole("button", { name: "c.txt" });
    fireEvent.click(chip);
    expect(openFile).toHaveBeenCalledWith({ path: "./c.txt" }, expect.objectContaining({ workspaceId: "w1" }));
    await waitFor(() => expect(group.querySelector(".nx-attachment-file img")?.getAttribute("src")).toBe("data:image/png;base64,AQ=="));
    for (const target of [screen.getByRole("button", { name: "画像" }), chip, screen.getByAltText("a.png"), group.querySelector("video")!]) {
      fireEvent.contextMenu(target);
      expect(screen.getByRole("menuitem", { name: "ファイル名コピー" })).toBeTruthy();
      expect(screen.queryByRole("menuitem", { name: "生テキスト表示" })).toBeNull();
      fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" });
    }
    vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => {});
    for (const [thumb, name, selector] of [
      [screen.getByAltText("a.png"), "a.png", "img"],
      [group.querySelector(".rm-media-thumb")!, "b.mp4", "video[controls]"],
    ] as const) {
      fireEvent.click(thumb);
      const dialog = screen.getByRole("dialog", { name });
      fireEvent.contextMenu(dialog.querySelector(selector)!);
      expect(screen.queryByRole("menu")).toBeNull();
      fireEvent.keyDown(window, { key: "Escape" });
    }
  });

  it("折りたたんだ送信済みプロンプトは編集ボタンを表示せず、折りたたんだままコピーできる", async () => {
    const writeText = vi.fn(async () => {});
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    const events = [
      persisted(1, { kind: "user_message", turn_id: "t1", content: "一行目\n\n  二行目" }),
      ...HISTORY.slice(1),
    ];
    await mount("claude-cli", { events });
    const user = await waitFor(() => document.querySelector<HTMLElement>('[data-role="user"]')!);
    const toggle = within(user).getByRole("button", { name: "あなたのメッセージを折りたたむ" });
    const body = document.getElementById(toggle.getAttribute("aria-controls")!)!;
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(body.dataset.open).toBe("true");
    expect(user.querySelector(".message-preview")).toBeNull();

    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(toggle.getAttribute("aria-label")).toBe("あなたのメッセージを展開する");
    expect(user.dataset.collapsed).toBe("true");
    expect(body.dataset.open).toBe("false");
    expect(body.getAttribute("aria-hidden")).toBe("true");
    expect(body.hasAttribute("inert")).toBe(true);
    expect(Array.from(body.querySelectorAll(".rm-paragraph"), (p) => p.textContent?.trim())).toEqual(["一行目", "二行目"]);
    const previewEl = user.querySelector<HTMLElement>(".message-preview")!;
    expect(previewEl.textContent).toBe("一行目 二行目");
    expect(toggle.getAttribute("aria-describedby")).toBe(previewEl.id);
    expect(within(user).queryByRole("button", { name: /編集|edit/i })).toBeNull();

    fireEvent.click(within(user).getByRole("button", { name: "コピー" }));
    await within(user).findByText("コピーしました");
    expect(writeText).toHaveBeenCalledWith("一行目\n\n  二行目");
    expect(toggle.getAttribute("aria-expanded")).toBe("false");

    fireEvent.click(toggle);
    expect(user.dataset.collapsed).toBeUndefined();
    expect(body.hasAttribute("inert")).toBe(false);
    expect(user.querySelector(".message-preview")).toBeNull();
  });

  it("アシスタント出力を個別に折りたたむと本文・作業経過・メタ情報を隠し、要対応の通知は表示したままにする", async () => {
    const events = [
      ...WORK_HISTORY.slice(0, 9),
      persisted(10, { kind: "attention_required", turn_id: "t1", attention_id: "a1", reason: "approval", title: "Bash の実行承認" }),
      persisted(11, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
    ];
    await mount("claude-cli", { events });
    const assistant = await waitFor(() => document.querySelector<HTMLElement>('[data-role="assistant"]')!);
    const toggle = within(assistant).getByRole("button", { name: "アシスタントのメッセージを折りたたむ" });
    const body = document.getElementById(toggle.getAttribute("aria-controls")!)!;
    expect(body.querySelector(".work-group")).toBeTruthy();
    expect(body.querySelector(".turn-meta")).toBeTruthy();
    expect(body.textContent).toContain("結果です");

    fireEvent.click(toggle);
    expect(assistant.dataset.collapsed).toBe("true");
    expect(body.dataset.open).toBe("false");
    expect(body.hasAttribute("inert")).toBe(true);
    expect(assistant.querySelector(".message-preview")!.textContent).toBe("結果です");
    const notice = assistant.querySelector<HTMLElement>('[data-tone="attention"]')!;
    expect(notice.textContent).toContain("Bash の実行承認");
    expect(body.contains(notice)).toBe(false);

    fireEvent.click(toggle);
    expect(body.dataset.open).toBe("true");
    expect(assistant.querySelector(".message-preview")).toBeNull();
  });

  it("本文の無いアシスタント出力は折りたたみ時に思考プロセスを要約として示す", async () => {
    await mount("claude-cli", { events: [...WORK_HISTORY.slice(0, 3), WORK_HISTORY[9]] });
    const assistant = await waitFor(() => document.querySelector<HTMLElement>('[data-role="assistant"]')!);
    fireEvent.click(within(assistant).getByRole("button", { name: "アシスタントのメッセージを折りたたむ" }));
    expect(assistant.querySelector(".message-preview")!.textContent).toBe("思考プロセス");
  });

  it("ヘッダの一括操作で全ターンのメッセージを折りたたみ・展開し、その後も個別に開閉できる", async () => {
    const events = [
      ...HISTORY,
      persisted(5, { kind: "user_message", turn_id: "t2", content: "次の質問" }),
      persisted(6, { kind: "turn_started", turn_id: "t2" }),
      persisted(7, { kind: "text_delta", turn_id: "t2", delta: "次の回答" }),
      persisted(8, { kind: "turn_finished", turn_id: "t2", stop_reason: "completed" }),
    ];
    await mount("claude-cli", { events });
    await waitFor(() => expect(document.querySelectorAll(".message")).toHaveLength(4));
    const messages = () => Array.from(document.querySelectorAll<HTMLElement>(".message"));
    const header = document.querySelector<HTMLElement>(".agent-header")!;

    const collapseAll = within(header).getByRole("button", { name: "すべて折りたたむ" });
    expect(collapseAll.dataset.collapsed).toBeUndefined();
    fireEvent.click(collapseAll);
    expect(messages().every((message) => message.dataset.collapsed === "true")).toBe(true);
    const expandAll = within(header).getByRole("button", { name: "すべて展開" });
    expect(expandAll.dataset.collapsed).toBe("true");

    const [, firstAssistant] = messages();
    fireEvent.click(within(firstAssistant).getByRole("button", { name: "アシスタントのメッセージを展開する" }));
    expect(firstAssistant.dataset.collapsed).toBeUndefined();
    expect(messages().filter((message) => message.dataset.collapsed === "true")).toHaveLength(3);

    fireEvent.click(expandAll);
    expect(messages().some((message) => message.dataset.collapsed === "true")).toBe(false);
    expect(within(header).getByRole("button", { name: "すべて折りたたむ" })).toBeTruthy();

    fireEvent.click(within(messages()[2]).getByRole("button", { name: "あなたのメッセージを折りたたむ" }));
    expect(messages()[2].dataset.collapsed).toBe("true");
  });

  it("ターンが無い間は一括開閉ボタンを表示しない", async () => {
    await mount("claude-cli");
    await screen.findByText("まだメッセージはありません。最初のプロンプトを送信してください。");
    expect(screen.queryByRole("button", { name: "すべて折りたたむ" })).toBeNull();
  });

  it("140 文字超の要約はサロゲートペア絵文字を壊さず省略記号を付け、本文・思考なしの終了ターンは終了理由を示す", async () => {
    const longPrompt = `${"a".repeat(139)}🚀続きのテキスト`;
    const events = [
      persisted(1, { kind: "user_message", turn_id: "t1", content: longPrompt }),
      persisted(2, { kind: "turn_started", turn_id: "t1" }),
      persisted(3, { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "Bash", arguments_json: "{}" }),
      persisted(4, { kind: "turn_finished", turn_id: "t1", stop_reason: "cancelled" }),
    ];
    await mount("claude-cli", { events });
    const user = await waitFor(() => document.querySelector<HTMLElement>('[data-role="user"]')!);
    fireEvent.click(within(user).getByRole("button", { name: "あなたのメッセージを折りたたむ" }));
    expect(user.querySelector(".message-preview")!.textContent).toBe(`${"a".repeat(139)}🚀…`);

    const assistant = document.querySelector<HTMLElement>('[data-role="assistant"]')!;
    fireEvent.click(within(assistant).getByRole("button", { name: "アシスタントのメッセージを折りたたむ" }));
    expect(assistant.querySelector(".message-preview")!.textContent).toBe("キャンセル済み");
  });

  it("一括折りたたみ後にライブ到着した新規ターンは開いたまま表示し、別セッション切替時に同じ turnId へ状態を持ち越さない", async () => {
    const secondSession = session("s2", "claude-cli", { title: "別セッション" });
    const eventsBySession: Record<string, PersistedSessionEvent[]> = {
      s1: HISTORY,
      s2: [
        persisted(1, { kind: "user_message", turn_id: "t1", content: "別セッションの質問" }),
        persisted(2, { kind: "turn_started", turn_id: "t1" }),
        persisted(3, { kind: "text_delta", turn_id: "t1", delta: "別セッションの回答" }),
        persisted(4, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
      ],
    };
    let switchSession!: (id: string) => void;
    function Switcher() {
      const [id, setId] = useState("s1");
      switchSession = setId;
      return <AgentSessionPanel sessionId={id} onTitle={() => {}} />;
    }
    const { store } = await mountPanel(
      {
        "driver.list": () => ({
          drivers: [{ driver_id: "claude-cli", display_name: "Claude Code", capabilities: {}, availability: { available: true } }],
        }),
        "session.list": () => ({ sessions: [session("s1", "claude-cli"), secondSession] }),
        "session.events": (params) => {
          const id = (params as { session_id: string }).session_id;
          const evs = eventsBySession[id] ?? [];
          return { session_id: id, events: evs, has_more: false, next_after_seq_id: evs.at(-1)?.seq_id ?? 0 };
        },
        "harness.list": () => ({ harnesses: [], providers: PROVIDERS }),
        "provider.connections.list": () => ({ providers: CONNECTIONS, checked_at_ms: 1 }),
        "glossary.settings.get": () => ({ annotations_enabled: false }),
        "glossary.list": () => ({ entries: [] }),
      },
      <Switcher />,
    );
    await waitFor(() => expect(document.querySelectorAll(".message")).toHaveLength(2));
    fireEvent.click(screen.getByRole("button", { name: "すべて折りたたむ" }));
    expect(Array.from(document.querySelectorAll<HTMLElement>(".message")).every((el) => el.dataset.collapsed === "true")).toBe(true);

    // ライブイベントで新規ターンが到着しても開いたまま表示される。
    act(() => {
      store.onEnvelope({ seq_id: 10, timestamp_ms: 10, event: { type: "agent_event", session_id: "s1", event: { kind: "user_message", turn_id: "t2", content: "新ターン" } } });
      store.onEnvelope({ seq_id: 11, timestamp_ms: 11, event: { type: "agent_event", session_id: "s1", event: { kind: "turn_started", turn_id: "t2" } } });
      store.onEnvelope({ seq_id: 12, timestamp_ms: 12, event: { type: "agent_event", session_id: "s1", event: { kind: "text_delta", turn_id: "t2", delta: "新応答" } } });
    });
    await waitFor(() => expect(document.querySelectorAll(".message")).toHaveLength(4));
    const afterLive = Array.from(document.querySelectorAll<HTMLElement>(".message"));
    expect(afterLive[0].dataset.collapsed).toBe("true");
    expect(afterLive[1].dataset.collapsed).toBe("true");
    expect(afterLive[2].dataset.collapsed).toBeUndefined();
    expect(afterLive[3].dataset.collapsed).toBeUndefined();

    // 同じ turnId ("t1") を持つ別セッションへ切り替えても折りたたみ状態を引き継がない。
    act(() => switchSession("s2"));
    await screen.findByText("別セッションの回答");
    expect(screen.getByRole("button", { name: "すべて折りたたむ" })).toBeTruthy();
    expect(Array.from(document.querySelectorAll<HTMLElement>(".message")).every((el) => el.dataset.collapsed === undefined)).toBe(true);
  });

  it("composer.submit が既定の Enter なら Enter で送り、Shift+Enter・IME 変換中の Enter では送らない", async () => {
    const { prompt, callsOf } = await mount("claude-cli");
    expect(screen.getByText("Enter で送信 / Shift+Enter で改行")).toBeTruthy();
    fireEvent.change(prompt, { target: { value: "こんにちは" } });
    fireEvent.keyDown(prompt, { key: "Enter", shiftKey: true });
    fireEvent.keyDown(prompt, { key: "Enter", isComposing: true });
    fireEvent.keyDown(prompt, { key: "Enter", keyCode: 229 });
    expect(callsOf("session.send_turn")).toEqual([]);

    fireEvent.keyDown(prompt, { key: "Enter" });
    await waitFor(() => expect(callsOf("session.send_turn")).toEqual([{ session_id: "s1", prompt: "こんにちは" }]));
    await waitFor(() => expect(prompt.value).toBe(""));
  });

  it.each<{ combo: KeyCombo; hint: string; send: Partial<KeyboardEventInit>; newline: Partial<KeyboardEventInit>[] }>([
    {
      combo: "Mod+Enter",
      hint: "Ctrl+Enter で送信 / Enter で改行",
      send: { ctrlKey: true },
      newline: [{}, { shiftKey: true }, { altKey: true }],
    },
    {
      combo: "Shift+Enter",
      hint: "Shift+Enter で送信 / Enter で改行",
      send: { shiftKey: true },
      newline: [{}, { ctrlKey: true }, { altKey: true }],
    },
    {
      combo: "Alt+Enter",
      hint: "Alt+Enter で送信 / Enter で改行",
      send: { altKey: true },
      newline: [{}, { shiftKey: true }, { ctrlKey: true }],
    },
  ])("composer.submit が $combo のときはそのコンボでだけ送り、他の Enter は改行に任せる", async ({ combo, hint, send, newline }) => {
    setKeybind("composer.submit", combo);
    const { prompt, callsOf } = await mount("claude-cli", { overrides: { reasoning_effort: "high" } });
    expect(screen.getByText(hint)).toBeTruthy();
    expect(screen.getByRole("button", { name: "送信" }).getAttribute("title")).toBe(`送信 (${hint.split(" で送信")[0]})`);
    fireEvent.change(prompt, { target: { value: "続けて" } });
    for (const init of newline) {
      expect(fireEvent.keyDown(prompt, { key: "Enter", ...init })).toBe(true);
    }
    expect(fireEvent.keyDown(prompt, { key: "Enter", ...send, isComposing: true })).toBe(true);
    expect(callsOf("session.send_turn")).toEqual([]);
    expect(fireEvent.keyDown(prompt, { key: "Enter", ...send })).toBe(false);
    await waitFor(() =>
      expect(callsOf("session.send_turn")).toEqual([{ session_id: "s1", prompt: "続けて", reasoning_effort: "high" }]),
    );
  });

  it("composer.submit が未割当なら Enter 系では送らず改行し、送信ボタンでだけ送る", async () => {
    setKeybind("composer.submit", null);
    const { prompt, callsOf } = await mount("claude-cli");
    expect(screen.getByText("送信ボタンで送信 / Enter で改行")).toBeTruthy();
    fireEvent.change(prompt, { target: { value: "ボタンで送る" } });
    for (const init of [{}, { shiftKey: true }, { ctrlKey: true }, { altKey: true }]) {
      expect(fireEvent.keyDown(prompt, { key: "Enter", ...init })).toBe(true);
    }
    expect(callsOf("session.send_turn")).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "送信" }));
    await waitFor(() => expect(callsOf("session.send_turn")).toEqual([{ session_id: "s1", prompt: "ボタンで送る" }]));
  });

  it("起動待ちの送信直後に入力欄を空にして仮ターンを出し、停止・キャンセル・キュー投入を受け付け、失敗時は入力を復元する", async () => {
    const sending = deferred<unknown>();
    const { prompt, callsOf } = await mount("claude-cli", { handlers: { "session.send_turn": () => sending.promise } });
    fireEvent.change(prompt, { target: { value: "調べて" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    expect(prompt.value).toBe("");
    const turn = document.querySelector<HTMLElement>("article.turn")!;
    expect(turn.querySelector(".message-body")!.textContent).toBe("調べて");
    expect(turn.querySelector(".work-pulse")).toBeTruthy();
    expect(turn.querySelector(".work-group-label")!.textContent).toMatch(/^作業中 \d+秒$/);

    expect((screen.getByRole("button", { name: "停止" }) as HTMLButtonElement).disabled).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "キャンセル" }));
    await waitFor(() => expect(callsOf("session.cancel_turn")).toEqual([{ session_id: "s1" }]));

    fireEvent.change(prompt, { target: { value: "続けて" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    expect(within(screen.getByRole("region", { name: "待機キュー (1)" })).getByText("続けて")).toBeTruthy();
    expect(callsOf("session.send_turn")).toHaveLength(1);

    await act(async () => sending.reject(new Error("send failed")));
    await waitFor(() => expect(prompt.value).toBe("調べて"));
    expect(document.querySelector("article.turn")).toBeNull();
    expect(screen.getByRole("alert").textContent).toContain("send failed");
    expect(screen.getByRole("button", { name: "再開して送信" })).toBeTruthy();
  });

  it("送信失敗時に添付も復元し、その間に書かれた新しい入力は上書きしない", async () => {
    let sending = deferred<unknown>();
    const { prompt } = await mount("claude-cli", {
      handlers: {
        "session.stage_attachment": () => ({
          attachment_id: "att-1",
          kind: "text_file",
          display_name: "notes.txt",
          staged_path: "/data/notes.txt",
          byte_length: 4,
        }),
        "session.send_turn": () => sending.promise,
      },
    });
    const send = () => screen.getByRole("button", { name: "送信" }) as HTMLButtonElement;
    fireEvent.change(screen.getByLabelText("ファイルを添付", { selector: "input" }), {
      target: { files: [new File(["memo"], "notes.txt", { type: "text/plain" })] },
    });
    fireEvent.change(prompt, { target: { value: "見て" } });
    await waitFor(() => expect(send().disabled).toBe(false));
    fireEvent.click(send());
    expect(screen.getByText("notes.txt").closest('[data-role="user"]')).toBeTruthy();
    await act(async () => sending.reject(new Error("send failed")));
    await waitFor(() => expect(prompt.value).toBe("見て"));
    expect(screen.getByText("notes.txt")).toBeTruthy();

    sending = deferred<unknown>();
    fireEvent.click(send());
    fireEvent.change(prompt, { target: { value: "別の入力" } });
    await act(async () => sending.reject(new Error("send failed")));
    await screen.findByRole("alert");
    expect(prompt.value).toBe("別の入力");
    expect(screen.queryByText("notes.txt")).toBeNull();
  });

  it("実ターンのイベントが届いたら仮ターンと置き換え、送信内容を二重に表示しない", async () => {
    const sending = deferred<unknown>();
    const { prompt, emit } = await mount("claude-cli", { handlers: { "session.send_turn": () => sending.promise } });
    fireEvent.change(prompt, { target: { value: "実行して" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    expect(screen.getAllByText("実行して")).toHaveLength(1);

    emit({ type: "agent_event", session_id: "s1", event: { kind: "user_message", turn_id: "t1", content: "実行して" } });
    expect(screen.getAllByText("実行して")).toHaveLength(1);
    emit({ type: "session_updated", session: session("s1", "claude-cli", { status: "running" }) });
    emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_started", turn_id: "t1" } });
    expect(document.querySelectorAll("article.turn")).toHaveLength(1);
    expect(document.querySelectorAll(".work-pulse")).toHaveLength(1);
    await act(async () => sending.resolve({}));
    expect(document.querySelectorAll("article.turn")).toHaveLength(1);
  });

  it("「今すぐ反映」の待機中に停止したセッションへは待機プロンプトを送信しない", async () => {
    const { prompt, callsOf, emit, store } = await mount("claude-cli", {
      overrides: { status: "running" },
      handlers: {
        "session.stop": () => {
          setTimeout(() => emit({ type: "session_updated", session: session("s1", "claude-cli", { status: "stopped" }) }));
          return {};
        },
      },
    });
    fireEvent.change(prompt, { target: { value: "割り込み" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    const interrupt = screen.getByRole("button", { name: "今すぐ反映" }) as HTMLButtonElement;
    const stop = screen.getByRole("button", { name: "停止" }) as HTMLButtonElement;
    fireEvent.click(interrupt);
    expect(interrupt.disabled).toBe(true);
    await waitFor(() => expect(callsOf("session.cancel_turn")).toHaveLength(1));
    await waitFor(() => expect(stop.disabled).toBe(false));
    fireEvent.click(stop);
    await waitFor(() => expect(store.getState().sessions.s1.status).toBe("stopped"));
    await waitFor(() => expect(interrupt.disabled).toBe(false));
    expect(callsOf("session.send_turn")).toEqual([]);
    expect(store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["割り込み"]);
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

  it("パネルをアンマウントした後も待機キューの添付・reasoning_effortが保持されたままターン完了で自動送信される", async () => {
    const { prompt, callsOf, emit, store, view } = await mount("claude-cli", {
      overrides: { status: "running", reasoning_effort: "high" },
      handlers: {
        "driver.list": () => ({
          drivers: [
            {
              driver_id: "claude-cli",
              display_name: "Claude Code",
              capabilities: { supports_mid_turn_steer: false },
              availability: { available: true },
            },
          ],
        }),
      },
    });
    fireEvent.change(prompt, { target: { value: "背景送出テスト" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    expect(store.getState().queuedPrompts.s1?.[0]).toMatchObject({
      prompt: "背景送出テスト",
      reasoningEffort: "high",
    });
    // 非ステア実行中の待機表示が出ていること
    expect(document.querySelector('[data-queue-waiting="true"]')).toBeTruthy();

    // 別ビュー/別セッションへ切り替わってパネルがアンマウントされる
    view.unmount();

    emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } });
    await waitFor(() =>
      expect(callsOf("session.send_turn")).toEqual([
        { session_id: "s1", prompt: "背景送出テスト", reasoning_effort: "high" },
      ]),
    );
    await waitFor(() => expect(store.getState().queuedPrompts.s1).toBeUndefined());
  });

  describe("途中ステアリング", () => {
    const STEERED = { turn_id: "t1", accepted_seq_id: 1, delivery: "steered" };
    const agentEvent = (event: NormalizedAgentEvent) => ({ type: "agent_event" as const, session_id: "s1", event });
    const conflict = () => new DaemonRpcError({ code: "conflict", message: "turn is not steerable" });
    const send = (prompt: HTMLTextAreaElement, text: string) => {
      fireEvent.change(prompt, { target: { value: text } });
      fireEvent.keyDown(prompt, { key: "Enter" });
    };
    const roles = () => [...document.querySelectorAll<HTMLElement>("article.turn .message")].map((m) => m.dataset.role);

    /** 途中送信に対応するドライバーで、出力の始まった実行中ターン t1 を表示する。 */
    async function mountRunning(handlers: Record<string, (params: unknown) => unknown>, supported = true) {
      const mounted = await mount("claude-cli", {
        overrides: { status: "running" },
        handlers: {
          "driver.list": () => ({
            drivers: [
              {
                driver_id: "claude-cli",
                display_name: "Claude Code",
                capabilities: { supports_mid_turn_steer: supported },
                availability: { available: true },
              },
            ],
          }),
          ...handlers,
        },
      });
      mounted.emit(agentEvent({ kind: "user_message", turn_id: "t1", content: "初回" }));
      mounted.emit(agentEvent({ kind: "turn_started", turn_id: "t1" }));
      mounted.emit(agentEvent({ kind: "text_delta", turn_id: "t1", delta: "前半の出力" }));
      return mounted;
    }

    it("待機キューへ積まず即座に入力欄を空けて発話を表示し、連続送信を送信順に 1 件ずつ session.steer で送る", async () => {
      const steers = [deferred<unknown>(), deferred<unknown>()];
      let index = 0;
      const { prompt, callsOf, emit, store } = await mountRunning({ "session.steer": () => steers[index++].promise });
      send(prompt, "追加1");
      expect(prompt.value).toBe("");
      expect(roles()).toEqual(["user", "assistant", "user", "assistant"]);
      send(prompt, "追加2");
      expect(roles()).toEqual(["user", "assistant", "user", "user", "assistant"]);
      expect(store.getState().queuedPrompts.s1).toBeUndefined();
      await waitFor(() => expect(callsOf("session.steer")).toEqual([{ session_id: "s1", prompt: "追加1" }]));

      // イベントが RPC 応答より先に届いても、応答が先でも二重に表示しない。
      emit(agentEvent({ kind: "user_message", turn_id: "t1", content: "追加1" }));
      expect(screen.getAllByText("追加1")).toHaveLength(1);
      expect(screen.getAllByText("追加2")).toHaveLength(1);
      await act(async () => steers[0].resolve(STEERED));
      await waitFor(() => expect(callsOf("session.steer")).toHaveLength(2));
      expect(screen.getAllByText("追加1")).toHaveLength(1);
      await act(async () => steers[1].resolve(STEERED));
      expect(screen.getAllByText("追加2")).toHaveLength(1);
      emit(agentEvent({ kind: "user_message", turn_id: "t1", content: "追加2" }));
      expect(screen.getAllByText("追加2")).toHaveLength(1);

      emit(agentEvent({ kind: "text_delta", turn_id: "t1", delta: "後半の出力" }));
      expect(roles()).toEqual(["user", "assistant", "user", "user", "assistant"]);
      const last = [...document.querySelectorAll<HTMLElement>("article.turn .message")].pop()!;
      expect(last.textContent).toContain("後半の出力");
      expect(document.querySelectorAll("article.turn .message .tone-dot")).toHaveLength(1);
      expect(callsOf("session.send_turn")).toEqual([]);
    });

    it("ターン終了済みで新規ターンとして受理されても、仮表示と実ターンを二重に表示しない", async () => {
      const steering = deferred<unknown>();
      const { prompt, emit } = await mountRunning({ "session.steer": () => steering.promise });
      send(prompt, "追加の指示");
      emit(agentEvent({ kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }));
      expect(screen.getAllByText("追加の指示")).toHaveLength(1);
      emit(agentEvent({ kind: "user_message", turn_id: "t2", content: "追加の指示" }));
      expect(screen.getAllByText("追加の指示")).toHaveLength(1);
      await act(async () => steering.resolve({ turn_id: "t2", accepted_seq_id: 9, delivery: "started_new_turn" }));
      expect(screen.getAllByText("追加の指示")).toHaveLength(1);
      expect(document.querySelectorAll("article.turn")).toHaveLength(2);
    });

    it("履歴の再取得でも発話と出力を時系列に復元し、途中発話は編集ボタンを表示せず折りたためる", async () => {
      await mount("claude-cli", {
        events: [
          persisted(1, { kind: "user_message", turn_id: "t1", content: "初回" }),
          persisted(2, { kind: "turn_started", turn_id: "t1" }),
          persisted(3, { kind: "text_delta", turn_id: "t1", delta: "前半の出力" }),
          persisted(4, { kind: "user_message", turn_id: "t1", content: "途中の指示" }),
          persisted(5, { kind: "text_delta", turn_id: "t1", delta: "後半の出力" }),
          persisted(6, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
        ],
      });
      const items = [...document.querySelectorAll<HTMLElement>("article.turn .message")];
      expect(items.map((item) => item.dataset.role)).toEqual(["user", "assistant", "user", "assistant"]);
      ["初回", "前半の出力", "途中の指示", "後半の出力"].forEach((text, i) => expect(items[i].textContent).toContain(text));
      expect(items.map((item) => item.querySelectorAll(".turn-meta").length)).toEqual([0, 0, 0, 1]);

      expect(within(items[2]).queryByRole("button", { name: /編集|edit/i })).toBeNull();
      fireEvent.click(items[2].querySelector(".message-toggle")!);
      expect(items.map((item) => item.dataset.collapsed)).toEqual([undefined, undefined, "true", undefined]);
      fireEvent.click(screen.getByRole("button", { name: "すべて折りたたむ" }));
      expect(items.every((item) => item.dataset.collapsed === "true")).toBe(true);
    });

    it("途中発話の後も続く先行区間のツールだけをライブ表示し、応答なしで終わったターンは出力のある区間へ終了理由を出す", async () => {
      const { emit } = await mountRunning({});
      emit(agentEvent({ kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "Bash", arguments_json: "{}" }));
      emit(agentEvent({ kind: "user_message", turn_id: "t1", content: "追加" }));
      const items = () => [...document.querySelectorAll<HTMLElement>("article.turn .message")];
      expect(items()[1].querySelector('.work-group[data-live="true"]')).toBeTruthy();
      emit(agentEvent({ kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false }));
      expect(items()[1].querySelector('.work-group[data-live="true"]')).toBeNull();
      emit(agentEvent({ kind: "turn_finished", turn_id: "t1", stop_reason: "cancelled" }));
      expect(roles()).toEqual(["user", "assistant", "user"]);
      expect(items()[1].querySelector(".turn-meta")).toBeTruthy();
    });

    it("後続送信中も別ターンの開始後も先行の作業とツールを開いたままにする", async () => {
      const pending = deferred<unknown>();
      const { store, emit } = await mountRunning({ "session.send_turn": () => pending.promise }, false);
      emit(agentEvent({ kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "Bash", arguments_json: "{}" }));
      const tool = screen.getByRole("button", { name: /^Bash/ });
      const group = document.querySelector(".work-group-toggle")!;
      let sending: Promise<void>;
      act(() => {
        sending = store.sendTurn("s1", "後続");
      });
      expect(group.getAttribute("aria-expanded")).toBe("true");
      expect(tool.getAttribute("aria-expanded")).toBe("true");
      await act(async () => {
        pending.resolve({});
        await sending;
      });
      emit(agentEvent({ kind: "turn_started", turn_id: "t2" }));
      expect(group.getAttribute("aria-expanded")).toBe("true");
      expect(tool.getAttribute("aria-expanded")).toBe("true");
    });

    it("セッションが idle でも最新ターンの実行中は通常送信を待機させる", async () => {
      const { store, prompt, callsOf, emit } = await mountRunning({}, false);
      emit({ type: "session_updated", session: session("s1", "claude-cli") });
      send(prompt, "後続");
      expect(callsOf("session.send_turn")).toHaveLength(0);
      expect(store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["後続"]);
    });

    it("通常送信の conflict は入力を待機キューに残し、正常終了後に再送する", async () => {
      const rpc = vi.fn().mockRejectedValueOnce(conflict()).mockResolvedValue({});
      const { prompt, store, emit } = await mount("claude-cli", { handlers: { "session.send_turn": rpc } });
      send(prompt, "追加");
      await waitFor(() => expect(store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["追加"]));
      expect(prompt.value).toBe("");
      emit(agentEvent({ kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }));
      await waitFor(() => expect(rpc).toHaveBeenCalledTimes(2));
      expect(store.getState().queuedPrompts.s1).toBeUndefined();
    });

    it("非対応ドライバーと、先に待機中のプロンプトがある場合は従来どおり待機キューへ積む", async () => {
      const unsupported = await mountRunning({}, false);
      send(unsupported.prompt, "待機");
      expect(unsupported.store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["待機"]);
      expect(unsupported.callsOf("session.steer")).toEqual([]);
      cleanup();

      const supported = await mountRunning({});
      act(() => supported.store.enqueuePrompt("s1", { id: "q1", prompt: "先行", attachments: [], createdAtMs: 1 }));
      send(supported.prompt, "後続");
      expect(supported.store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["先行", "後続"]);
      expect(supported.callsOf("session.steer")).toEqual([]);
    });

    it("起動待ちの間は対応ドライバーでも待機キューへ積む", async () => {
      const sending = deferred<unknown>();
      const { prompt, callsOf, store } = await mountRunning({ "session.send_turn": () => sending.promise });
      let sent!: Promise<void>;
      act(() => void (sent = store.sendTurn("s1", "起動")));
      send(prompt, "後続");
      expect(store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["後続"]);
      expect(callsOf("session.steer")).toEqual([]);
      await act(async () => {
        sending.resolve({});
        await sent;
      });
    });

    it("実行中に conflict で拒否されたら待機キューへ退避し、後続の途中送信も順序を保って並べる", async () => {
      const steering = deferred<unknown>();
      const { prompt, callsOf, store } = await mountRunning({ "session.steer": () => steering.promise });
      send(prompt, "追加1");
      send(prompt, "追加2");
      await act(async () => steering.reject(conflict()));
      await waitFor(() =>
        expect(store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["追加1", "追加2"]),
      );
      expect(callsOf("session.steer")).toHaveLength(1);
      expect(roles()).toEqual(["user", "assistant"]);
      expect(screen.queryByRole("alert")).toBeNull();
      expect(prompt.value).toBe("");
    });

    it("conflict で待機キューへ退避した途中送信が tool_call_completed 境界で自動的に FIFO ステアリングドレインされる", async () => {
      const steerMock = vi
        .fn()
        .mockRejectedValueOnce(conflict())
        .mockResolvedValueOnce(STEERED)
        .mockResolvedValueOnce(STEERED);
      const { prompt, emit, store } = await mountRunning({ "session.steer": steerMock });
      send(prompt, "追加1");
      send(prompt, "追加2");
      await waitFor(() =>
        expect(store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["追加1", "追加2"]),
      );
      // ランナーの遅延ロード完了を待ってからツール完了境界を通知
      await store.getQueueRunner();
      emit(agentEvent({ kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: false }));
      await waitFor(() => expect(store.getState().queuedPrompts.s1).toBeUndefined());
      expect(steerMock.mock.calls.map((c) => c[0])).toEqual([
        { session_id: "s1", prompt: "追加1" },
        { session_id: "s1", prompt: "追加1" },
        { session_id: "s1", prompt: "追加2" },
      ]);
    });

    it.each([
      ["セッションが待機中", true],
      ["ターン終了だけが先に届いた", false],
    ])("%s の状態で conflict になったら通常送信へ切り替える", async (_name, statusUpdated) => {
      const steering = deferred<unknown>();
      const { prompt, callsOf, emit, store } = await mountRunning({ "session.steer": () => steering.promise });
      send(prompt, "追加");
      emit(agentEvent({ kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }));
      if (statusUpdated) emit({ type: "session_updated", session: session("s1", "claude-cli") });
      await act(async () => steering.reject(conflict()));
      await waitFor(() => expect(callsOf("session.send_turn")).toEqual([{ session_id: "s1", prompt: "追加" }]));
      expect(store.getState().queuedPrompts.s1).toBeUndefined();
    });

    it("その他のエラーは表示し、入力欄が空なら復元、次の下書きがあれば待機キューへ退避する", async () => {
      let steering = deferred<unknown>();
      const { prompt, store } = await mountRunning({ "session.steer": () => steering.promise });
      send(prompt, "追加");
      await act(async () => steering.reject(new Error("steer failed")));
      await waitFor(() => expect(prompt.value).toBe("追加"));
      expect(screen.getByRole("alert").textContent).toContain("steer failed");
      expect(roles()).toEqual(["user", "assistant"]);

      steering = deferred<unknown>();
      send(prompt, "追加");
      expect(screen.queryByRole("alert")).toBeNull();
      fireEvent.change(prompt, { target: { value: "次の下書き" } });
      await act(async () => steering.reject(new Error("steer failed")));
      await waitFor(() => expect(store.getState().queuedPrompts.s1?.map((item) => item.prompt)).toEqual(["追加"]));
      expect(prompt.value).toBe("次の下書き");
    });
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
    fireEvent.click(modelTrigger());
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

  it("閲覧専用セッションでは送信済みプロンプトにコピーを表示し、編集ボタンは表示しない", async () => {
    await mount("import:cursor", { events: HISTORY });
    const user = await waitFor(() => document.querySelector<HTMLElement>('[data-role="user"]')!);
    expect(within(user).getByRole("button", { name: "コピー" })).toBeTruthy();
    expect(within(user).queryByRole("button", { name: /編集|edit/i })).toBeNull();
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

  it("ヘッダからのファイルドロップでパネルに案内を表示し、一度だけ添付する", async () => {
    const openFile = vi.fn();
    const { callsOf } = await mount("claude-cli", {
      shellActions: { openFile, openUrl: vi.fn(), openLocalHtml: vi.fn(), registerGlossaryTerm: vi.fn(), openProviderSettings: vi.fn() },
      handlers: {
        "session.stage_attachment": () => ({
          attachment_id: "a", kind: "text_file", staged_path: "/data/note.txt", display_name: "note.txt", byte_length: 4,
        }),
      },
    });
    const header = document.querySelector(".agent-header")!;
    const dataTransfer = { types: ["Files"], files: [new File(["memo"], "note.txt", { type: "text/plain" })] };
    fireEvent.dragEnter(header, { dataTransfer });
    expect(screen.getByText("ファイルをドロップして添付").parentElement).toBe(header.parentElement);
    fireEvent.drop(header, { dataTransfer });
    expect(screen.queryByText("ファイルをドロップして添付")).toBeNull();
    await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(1));
    fireEvent.click(await screen.findByRole("button", { name: "note.txt" }));
    expect(openFile).toHaveBeenCalledWith({ path: "/data/note.txt" }, expect.objectContaining({ workspaceId: "w1" }));
    fireEvent.click(screen.getByRole("button", { name: "note.txt を削除" }));
    expect(openFile).toHaveBeenCalledTimes(1);
    expect(screen.queryByText("note.txt")).toBeNull();
  });

  it("デスクトップの画像参照にドロップ時のサイズとプレビューを表示する", async () => {
    let emit!: Parameters<NonNullable<typeof window.__NEXUM_FILE_DROP__>["onDropEvent"]>[0];
    vi.stubGlobal("URL", class extends URL {
      static createObjectURL = vi.fn(() => "blob:shot");
      static revokeObjectURL = vi.fn();
    });
    window.__NEXUM_FILE_DROP__ = {
      onDropEvent: (listener) => {
        emit = listener;
        return () => {};
      },
    };
    try {
      const { callsOf } = await mount("claude-cli", {
        handlers: { "fs.preview_image": () => ({ mime_type: "image/png", data_base64: "AQ==", byte_length: 1 }) },
      });
      act(() => emit({ phase: "drop", items: [{ path: "/w/shot.png", name: "shot.png", isDirectory: false, byteLength: 123 }] }));
      expect(screen.getByText("123 B")).toBeTruthy();
      await waitFor(() => expect(document.querySelector("img.nx-attachment-thumb")?.getAttribute("src")).toBe("blob:shot"));
      expect(callsOf("fs.preview_image")).toEqual([{ session_id: "s1", workspace_id: "w1", path: "/w/shot.png" }]);
      expect(callsOf("session.stage_attachment")).toEqual([]);
    } finally {
      delete window.__NEXUM_FILE_DROP__;
    }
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

  it("ピアセッションは実行元 PC のバッジ・ドライバーを表示し、会話取得・ライブイベント・@ 補完でスコープ付き ID を使う", async () => {
    const id = "peer::pc_b::s9";
    const workspaceId = "peer::pc_b::w9";
    const remote = session(id, "codex", { workspace_id: workspaceId, title: "Remote chat" });
    const { callsOf, emit } = await mountPanel(
      {
        ...peerHandlers(remote),
        "workspace.search_files": () => ({ files: [{ relative_path: "src/lib.rs", is_dir: false }], truncated: false }),
      },
      <AgentSessionPanel sessionId={id} onTitle={() => {}} />,
    );
    const header = document.querySelector<HTMLElement>(".agent-header")!;
    expect(header.querySelector('[data-peer-badge="pc_b"]')!.textContent).toContain("Desk PC");
    expect(header.textContent).toContain("Codex CLI");
    expect(callsOf("session.events")[0]).toMatchObject({ session_id: id });
    // ピアのワークスペースは自端末に無いため、モデル一覧は自端末のワークスペースで取得する。
    expect(callsOf("harness.list")).toEqual([{ workspace_id: "w1" }]);

    emit({ type: "peer_agent_event", peer_id: "pc_b", session_id: id, event: { kind: "turn_started", turn_id: "t1" } });
    emit({ type: "peer_agent_event", peer_id: "pc_b", session_id: id, event: { kind: "text_delta", turn_id: "t1", delta: "遠隔の応答" } });
    expect(await screen.findByText("遠隔の応答")).toBeTruthy();

    const prompt = screen.getByRole("textbox", { name: "プロンプト" }) as HTMLTextAreaElement;
    act(() => prompt.focus());
    fireEvent.change(prompt, { target: { value: "見て @li", selectionStart: 7 } });
    await screen.findByText("src/lib.rs");
    expect(callsOf("workspace.search_files")).toEqual([{ workspace_id: workspaceId, query: "li", limit: 20 }]);
  });

  it("ピアセッションは自端末で無効でも同じドライバーのモデルだけを出す", async () => {
    const id = "peer::pc_b::s9";
    const remote = session(id, "claude-cli", { workspace_id: "peer::pc_b::w9" });
    await mountPanel(
      {
        ...peerHandlers(remote),
        "provider.connections.list": () => ({
          providers: [connection("claude-cli", "claude-cli", ["Opus 5.5"], { enabled: false }), ...CONNECTIONS.slice(1)],
          checked_at_ms: 1,
        }),
      },
      <AgentSessionPanel sessionId={id} onTitle={() => {}} />,
    );
    fireEvent.click(modelTrigger());
    await waitFor(() => expect(modelNames()).toEqual(["Opus 5.5"]));
  });

  it("ピアの内蔵ハーネスは自端末で利用不可でもプリセットのモデルで補い、自端末のプロバイダー設定を開かせない", async () => {
    const id = "peer::pc_b::s9";
    const remote = session(id, "nexum-harness", { workspace_id: "peer::pc_b::w9" });
    const openProviderSettings = vi.fn();
    await mountPanel(
      {
        ...peerHandlers(remote),
        "provider.connections.list": () => ({
          providers: [connection("anthropic", "nexum-harness", ["Harness Claude"], { usable: false })],
          checked_at_ms: 1,
        }),
      },
      <AgentSessionPanel
        sessionId={id}
        onTitle={() => {}}
        shellActions={{ openFile: vi.fn(), openUrl: vi.fn(), openLocalHtml: vi.fn(), registerGlossaryTerm: vi.fn(), openProviderSettings }}
      />,
    );
    fireEvent.click(modelTrigger());
    await waitFor(() => expect(modelNames()).toEqual(["Opus 5.5"]));
  });

  it("ピアセッションでモデル候補が 0 件でも自端末のプロバイダー設定ボタンを出さない", async () => {
    const id = "peer::pc_b::s9";
    const remote = session(id, "claude-cli", { workspace_id: "peer::pc_b::w9" });
    await mountPanel(
      {
        ...peerHandlers(remote),
        "provider.connections.list": () => ({
          providers: [connection("claude-cli", "claude-cli", ["Opus 5.5"], { usable: false, installed: false })],
          checked_at_ms: 1,
        }),
      },
      <AgentSessionPanel
        sessionId={id}
        onTitle={() => {}}
        shellActions={{ openFile: vi.fn(), openUrl: vi.fn(), openLocalHtml: vi.fn(), registerGlossaryTerm: vi.fn(), openProviderSettings: vi.fn() }}
      />,
    );
    fireEvent.click(modelTrigger());
    expect(await screen.findByText("利用可能なモデルがありません。プロバイダーを有効化・認証してください。")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "プロバイダー設定を開く" })).toBeNull();
  });

  it("同期済みピアセッションでは自端末未導入プロバイダのモデルが選択でき、自端末向け loadProviderConnections を呼ばない", async () => {
    const id = "peer::pc_b::s9";
    const remote = session(id, "acp:gemini", { workspace_id: "peer::pc_b::w9" });
    const base = peerHandlers(remote);
    const { callsOf } = await mountPanel(
      {
        ...base,
        "peer_group.status": () => ({
          ...base["peer_group.status"](),
          members: [
            {
              peer_id: "pc_b",
              display_name: "Workstation B",
              role: "member",
              is_self: false,
              status: "online",
              workspace_count: 1,
              session_count: 1,
              drivers: [
                {
                  driver_id: "acp:gemini",
                  display_name: "Gemini CLI",
                  capabilities: {
                    supports_streaming: true,
                    supports_native_resume: false,
                    supports_fork_session: false,
                    supports_cancel: true,
                    supports_remote_target: false,
                    supports_mid_turn_steer: false,
                    auth_layer: "plan_cli",
                  },
                  availability: { available: true },
                },
              ],
            },
          ],
          peer_provider_connections: {
            pc_b: [
              connection("acp:gemini", "acp:gemini", ["Gemini 2.5 Pro"], {
                default_model_id: "Gemini 2.5 Pro",
                default_reasoning_effort: "medium",
              }),
            ],
          },
        }),
        "provider.connections.list": () => ({
          providers: [connection("acp:gemini", "acp:gemini", [], { installed: false, usable: false })],
          checked_at_ms: 1,
        }),
      },
      <AgentSessionPanel sessionId={id} onTitle={() => {}} />,
    );
    fireEvent.click(modelTrigger());
    await waitFor(() => expect(modelNames()).toEqual(["Gemini 2.5 Pro"]));
    expect(callsOf("provider.connections.list")).toHaveLength(0);
  });

  it("同期済みピアセッションでは同一ドライバーでも接続先のモデル・既定値・推論レベル・コンテキスト上限を優先反映する", async () => {
    const id = "peer::pc_b::s9";
    const remote = session(id, "acp:codex", { workspace_id: "peer::pc_b::w9" });
    const base = peerHandlers(remote);
    await mountPanel(
      {
        ...base,
        "session.events": () => ({
          events: [
            persisted(1, { kind: "turn_started", turn_id: "t1" }),
            persisted(2, {
              kind: "usage_reported",
              turn_id: "t1",
              input_tokens: 50_000,
              output_tokens: 1_000,
            }),
            persisted(3, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
          ],
          has_more: false,
        }),
        "peer_group.status": () => ({
          ...base["peer_group.status"](),
          members: [
            {
              peer_id: "pc_b",
              display_name: "Workstation B",
              role: "member",
              is_self: false,
              status: "online",
              workspace_count: 1,
              session_count: 1,
              drivers: [
                {
                  driver_id: "acp:codex",
                  display_name: "Codex",
                  capabilities: {
                    supports_streaming: true,
                    supports_native_resume: false,
                    supports_fork_session: false,
                    supports_cancel: true,
                    supports_remote_target: false,
                    supports_mid_turn_steer: false,
                    auth_layer: "plan_cli",
                  },
                  availability: { available: true },
                },
              ],
            },
          ],
          peer_provider_connections: {
            pc_b: [
              {
                ...connection("acp:codex", "acp:codex", []),
                available_models: [
                  {
                    model_id: "remote-custom-model",
                    display_name: "Remote Custom",
                    provider_id: "acp:codex",
                    driver_id: "acp:codex",
                    supports_reasoning: true,
                    context_window_tokens: 500_000,
                    is_default: true,
                    source: "live_probe",
                  },
                ],
                default_model_id: "remote-custom-model",
                default_reasoning_effort: "high",
              },
            ],
          },
        }),
        "provider.connections.list": () => ({
          providers: [
            connection("acp:codex", "acp:codex", ["local-only-model"], {
              default_model_id: "local-only-model",
              default_reasoning_effort: "low",
            }),
          ],
          checked_at_ms: 1,
        }),
      },
      <AgentSessionPanel sessionId={id} onTitle={() => {}} />,
    );
    expect(modelTrigger().textContent).toContain("Remote Custom");
    expect(modelTrigger().textContent?.toLowerCase()).toContain("high");
    expect(modelTrigger().textContent).not.toContain("local-only-model");
    await waitFor(() => expect(document.querySelector(".context-usage")?.textContent).toContain("10%"));
    fireEvent.click(modelTrigger());
    await waitFor(() => expect(modelNames()).toEqual(["Remote Custom"]));
  });

  it("同期済みピアで全プロバイダ無効時は自端末モデルやプリセットを誤表示しない", async () => {
    const id = "peer::pc_b::s9";
    const remote = session(id, "nexum-harness", { workspace_id: "peer::pc_b::w9" });
    const base = peerHandlers(remote);
    await mountPanel(
      {
        ...base,
        "peer_group.status": () => ({
          ...base["peer_group.status"](),
          peer_provider_connections: {
            pc_b: [connection("anthropic", "nexum-harness", ["Remote Claude"], { enabled: false, usable: false })],
          },
        }),
        "provider.connections.list": () => ({
          providers: [connection("anthropic", "nexum-harness", ["Local Claude"], { enabled: true, usable: true })],
          checked_at_ms: 1,
        }),
      },
      <AgentSessionPanel sessionId={id} onTitle={() => {}} />,
    );
    fireEvent.click(modelTrigger());
    expect(await screen.findByText("利用可能なモデルがありません。プロバイダーを有効化・認証してください。")).toBeTruthy();
    expect(screen.queryByText("Local Claude")).toBeNull();
    expect(screen.queryByText("Opus 5.5")).toBeNull();
  });

  it("ピアセッションでも peer_agent_event の正常完了で待機キューを自動送信し、エラーで一時停止する", async () => {
    const id = "peer::pc_b::s9";
    const remote = session(id, "codex", { workspace_id: "peer::pc_b::w9", status: "running" });
    const { callsOf, emit, store } = await mountPanel(
      { ...peerHandlers(remote), "session.send_turn": () => ({}) },
      <AgentSessionPanel sessionId={id} onTitle={() => {}} />,
    );
    const prompt = screen.getByRole("textbox", { name: "プロンプト" }) as HTMLTextAreaElement;
    for (const text of ["一つ目", "二つ目"]) {
      fireEvent.change(prompt, { target: { value: text } });
      fireEvent.keyDown(prompt, { key: "Enter" });
    }
    expect(callsOf("session.send_turn")).toEqual([]);

    emit({ type: "peer_agent_event", peer_id: "pc_b", session_id: id, event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } });
    await waitFor(() => expect(callsOf("session.send_turn")).toEqual([{ session_id: id, prompt: "一つ目" }]));
    await waitFor(() => expect(store.getState().queuedPrompts[id]?.map((item) => item.prompt)).toEqual(["二つ目"]));

    emit({ type: "peer_agent_event", peer_id: "pc_b", session_id: id, event: { kind: "turn_finished", turn_id: "t2", stop_reason: "error" } });
    expect(callsOf("session.send_turn")).toHaveLength(1);
    expect(await screen.findByRole("button", { name: "再開して送信" })).toBeTruthy();
  });

  it("ピアセッションのスコープ付き ID を自端末の用語集の文脈へ渡さない", async () => {
    const id = "peer::pc_b::s9";
    const remote = session(id, "codex", { workspace_id: "peer::pc_b::w9", project_id: "p-remote" });
    const { callsOf } = await mountPanel(
      {
        ...peerHandlers(remote),
        "glossary.settings.get": () => ({ annotations_enabled: true }),
      },
      <AgentSessionPanel sessionId={id} onTitle={() => {}} />,
    );
    const prompt = screen.getByRole("textbox", { name: "プロンプト" }) as HTMLTextAreaElement;
    act(() => prompt.focus());
    await act(() => new Promise((resolve) => setTimeout(resolve, 0)));
    expect(callsOf("glossary.list").length).toBeGreaterThan(0);
    for (const params of callsOf("glossary.list")) {
      expect(params).not.toHaveProperty("workspace_id");
      expect(params).not.toHaveProperty("project_id");
      expect(params).not.toHaveProperty("session_id");
    }
  });

  it("ピアセッションでは自端末のフォルダを添付できない", async () => {
    const id = "peer::pc_b::s9";
    await mountPanel(peerHandlers(session(id, "codex", { workspace_id: "peer::pc_b::w9" })), (
      <AgentSessionPanel sessionId={id} onTitle={() => {}} />
    ));
    expect(screen.getByRole("button", { name: i18n.t("composer.attachFile") })).toBeTruthy();
    expect(screen.queryByRole("button", { name: i18n.t("composer.attachFolder") })).toBeNull();
  });

  it("モデルピッカーでモデルと推論レベルを選ぶと session.update で保存する", async () => {
    const { callsOf } = await mount("claude-cli");
    await waitFor(() => expect(callsOf("harness.list")).toEqual([{ workspace_id: "w1" }]));
    fireEvent.click(modelTrigger());
    fireEvent.click(await screen.findByRole("option", { name: /Opus 5.5/ }));
    await waitFor(() =>
      expect(callsOf("session.update")[0]).toMatchObject({ session_id: "s1", update_model: true, model_override: "claude-opus-5-5" }),
    );
    expect(callsOf("session.update")[0]).not.toHaveProperty("driver_id");
  });

  it("既存セッションでも全ドライバーの有効かつ利用可能なプロバイダーのモデルをレール付きで出す", async () => {
    for (const driverId of ["claude-cli", "nexum-harness"]) {
      await mount(driverId);
      fireEvent.click(modelTrigger());
      await waitFor(() => expect(modelNames()).toEqual(["Opus 5.5", "Sonnet 5.5", "GPT Codex", "Harness Claude"]));
      expect(document.querySelector(".nx-mp-rail")).not.toBeNull();
      for (const hidden of ["Harness GPT", "Bedrock Claude", "Vertex Gemini", "Router Model", "Llama Local"]) {
        expect(screen.queryByText(hidden)).toBeNull();
      }
      cleanup();
    }
  });

  it("同じモデル ID を複数ドライバーで区別し、別ドライバーの候補を選ぶとドライバーごと切り替える", async () => {
    const sonnet = (providerId: string, driverId: string): ProviderConnectionView => ({
      ...connection(providerId, driverId, []),
      display_name: providerId === "claude-cli" ? "Claude Code CLI" : "AGY",
      available_models: [
        {
          model_id: "claude-sonnet-4-6",
          display_name: "Claude Sonnet 4.6",
          provider_id: providerId,
          driver_id: driverId,
          supports_reasoning: true,
          is_default: false,
          source: "preset",
        },
      ],
    });
    const { callsOf } = await mount("claude-cli", {
      overrides: { model_override: "claude-sonnet-4-6" },
      handlers: {
        "provider.connections.list": () => ({
          providers: [sonnet("claude-cli", "claude-cli"), sonnet("acp:agy", "acp:agy")],
          checked_at_ms: 1,
        }),
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: /Claude Sonnet 4\.6/ }));
    await waitFor(() => expect(screen.getAllByRole("option")).toHaveLength(2));
    const rows = screen.getAllByRole("option");
    expect(rows.map((row) => row.querySelector(".nx-mp-provider-badge")?.textContent)).toEqual(["Claude Code CLI", "AGY"]);
    expect(rows.map((row) => row.getAttribute("aria-selected"))).toEqual(["true", "false"]);

    fireEvent.click(rows[1]);
    await waitFor(() =>
      expect(callsOf("session.update")[0]).toMatchObject({
        session_id: "s1",
        driver_id: "acp:agy",
        update_model: true,
        model_override: "claude-sonnet-4-6",
      }),
    );
  });

  it("プロバイダーを絞ってカスタムモデル ID を適用するとそのプロバイダーのドライバーへ切り替える", async () => {
    const { callsOf } = await mount("claude-cli");
    fireEvent.click(modelTrigger());
    fireEvent.click(await screen.findByRole("tab", { name: "acp:codex" }));
    fireEvent.change(screen.getByRole("textbox", { name: "カスタムモデル ID" }), { target: { value: "gpt-custom" } });
    fireEvent.click(screen.getByRole("button", { name: "適用" }));
    await waitFor(() =>
      expect(callsOf("session.update")[0]).toMatchObject({ driver_id: "acp:codex", update_model: true, model_override: "gpt-custom" }),
    );
  });

  it("内蔵ハーネスで同じモデル ID を複数プロバイダーが出すとき、プロバイダー接頭辞で選択中を区別して保存する", async () => {
    const providers = [
      connection("gemini", "nexum-harness", ["Gemini Pro"]),
      connection("vertex", "nexum-harness", ["Gemini Pro"]),
    ];
    const { callsOf } = await mount("nexum-harness", {
      overrides: { model_override: "gemini::gemini-pro" },
      handlers: { "provider.connections.list": () => ({ providers, checked_at_ms: 1 }) },
    });
    fireEvent.click(await screen.findByRole("button", { name: /Gemini Pro/ }));
    await waitFor(() => expect(screen.getAllByRole("option")).toHaveLength(2));
    const rows = screen.getAllByRole("option");
    expect(rows.map((row) => row.querySelector(".nx-mp-provider-badge")?.textContent)).toEqual(["gemini", "vertex"]);
    expect(rows.map((row) => row.getAttribute("aria-selected"))).toEqual(["true", "false"]);

    fireEvent.click(rows[1]);
    await waitFor(() =>
      expect(callsOf("session.update")[0]).toMatchObject({ update_model: true, model_override: "vertex::gemini-pro" }),
    );
    expect(callsOf("session.update")[0]).not.toHaveProperty("driver_id");
  });

  it("ヘッダーの外部セッション ID はセッション情報に追従し、ドライバー切替で破棄されると消える", async () => {
    const { emit } = await mount("claude-cli", {
      overrides: { external_session_id: "native-1" },
      events: [persisted(1, { kind: "external_session_bound", external_session_id: "native-1" })],
    });
    expect(await screen.findByText(/外部セッション native-1/)).toBeTruthy();
    emit({ type: "session_updated", session: session("s1", "acp:codex") });
    await waitFor(() => expect(screen.queryByText(/外部セッション/)).toBeNull());
  });

  it("実行中はモデルピッカーを無効化する", async () => {
    await mount("claude-cli", { overrides: { status: "running" } });
    expect(modelTrigger().disabled).toBe(true);
    expect(modelTrigger().title).toBe("実行中はモデルを変更できません");
  });

  it("利用可能なモデルが 0 件なら空状態とプロバイダー設定を開くボタンを出す", async () => {
    const openProviderSettings = vi.fn();
    await mount("acp:codex", {
      handlers: {
        "provider.connections.list": () => ({
          providers: [connection("acp:codex", "acp:codex", ["GPT Codex"], { usable: false })],
          checked_at_ms: 1,
        }),
      },
      shellActions: { openFile: vi.fn(), openUrl: vi.fn(), openLocalHtml: vi.fn(), registerGlossaryTerm: vi.fn(), openProviderSettings },
    });
    fireEvent.click(modelTrigger());
    expect(await screen.findByText("利用可能なモデルがありません。プロバイダーを有効化・認証してください。")).toBeTruthy();
    expect(screen.getByRole("textbox", { name: "カスタムモデル ID" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "プロバイダー設定を開く" }));
    expect(openProviderSettings).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog", { name: "モデル" })).toBeNull();
  });

  it("選択中モデルのプロバイダーが無効化されたら空状態を出し、偽のプロバイダータブを作らない", async () => {
    const openProviderSettings = vi.fn();
    await mount("nexum-harness", {
      overrides: { model_override: "harness-claude" },
      handlers: {
        "provider.connections.list": () => ({
          providers: [connection("anthropic", "nexum-harness", ["Harness Claude"], { enabled: false, usable: false })],
          checked_at_ms: 1,
        }),
      },
      shellActions: { openFile: vi.fn(), openUrl: vi.fn(), openLocalHtml: vi.fn(), registerGlossaryTerm: vi.fn(), openProviderSettings },
    });
    const trigger = await screen.findByRole("button", { name: /harness-claude/ });
    expect(trigger.querySelector(".nx-model-picker-label")?.textContent).toBe("harness-claude");
    fireEvent.click(trigger);
    expect(await screen.findByText("利用可能なモデルがありません。プロバイダーを有効化・認証してください。")).toBeTruthy();
    expect(modelNames()).toEqual([]);
    expect(document.querySelector(".nx-mp-rail")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "プロバイダー設定を開く" }));
    expect(openProviderSettings).toHaveBeenCalledTimes(1);
  });

  it("provider_connections_changed で再取得した利用可能モデルへ追従する", async () => {
    let providers = [connection("acp:codex", "acp:codex", ["GPT Codex"], { usable: false })];
    const { emit, callsOf } = await mount("acp:codex", {
      handlers: { "provider.connections.list": () => ({ providers, checked_at_ms: 1 }) },
    });
    expect(callsOf("provider.connections.list")).toHaveLength(1);
    providers = [connection("acp:codex", "acp:codex", ["GPT Codex"])];
    emit({ type: "provider_connections_changed", checked_at_ms: 2 });
    fireEvent.click(modelTrigger());
    await waitFor(() => expect(modelNames()).toEqual(["GPT Codex"]));
  });

  it("実行中は作業区間より前のコードだけをハイライトする", async () => {
    const code = "\x60\x60\x60js\nconst a = 1;\n\x60\x60\x60";
    await mount("claude-cli", {
      overrides: { status: "running" },
      events: [
        persisted(1, { kind: "turn_started", turn_id: "t1" }),
        persisted(2, { kind: "text_delta", turn_id: "t1", delta: code }),
        persisted(3, { kind: "thought_delta", turn_id: "t1", delta: "調査" }),
        persisted(4, { kind: "text_delta", turn_id: "t1", delta: code }),
      ],
    });
    await waitFor(() => expect(document.querySelectorAll("code.nx-syntax")).toHaveLength(2));
    const [first, last] = document.querySelectorAll("code.nx-syntax");
    await waitFor(() => expect(first.getAttribute("data-highlighted")).toBe("true"));
    expect(last.hasAttribute("data-highlighted")).toBe(false);
  });

  it("思考とツール出力を UTF-8 の32 KBで打ち切り、個別に全文表示する", () => {
    const text = "あ".repeat(11000) + "末尾";
    render(<WorkProgressGroup
      parts={[{ kind: "thought", text }, { kind: "tool", callId: "c1" }]}
      toolCalls={{ c1: { callId: "c1", toolName: "Bash", argumentsJson: "{}", output: text, status: "running" } }}
      live
    />);
    fireEvent.click(screen.getByRole("button", { name: "思考プロセス" }));
    const buttons = screen.getAllByRole("button", { name: "全文を表示" });
    expect(buttons).toHaveLength(2);
    for (const button of buttons) {
      const body = button.parentElement!;
      expect(body.textContent).toBe("あ".repeat(10922) + "…全文を表示");
      fireEvent.click(button);
      expect(body.textContent).toBe(text);
    }
  });

  const WORK_HISTORY = [
    persisted(1, { kind: "user_message", turn_id: "t1", content: "調べて" }),
    persisted(2, { kind: "turn_started", turn_id: "t1" }),
    persisted(3, { kind: "thought_delta", turn_id: "t1", delta: "まず構成を確認する" }),
    persisted(4, { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "Bash", arguments_json: '{"cmd":"ls"}' }),
    persisted(5, { kind: "tool_call_completed", turn_id: "t1", call_id: "c1", is_error: true }),
    persisted(6, { kind: "tool_call_requested", turn_id: "t1", call_id: "c2", tool_name: "Read", arguments_json: "{}" }),
    persisted(7, { kind: "tool_call_output_delta", turn_id: "t1", call_id: "c2", delta: "README の内容" }),
    persisted(8, { kind: "tool_call_completed", turn_id: "t1", call_id: "c2", is_error: false }),
    persisted(9, { kind: "text_delta", turn_id: "t1", delta: "結果です" }),
    persisted(10, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
  ];

  /** 履歴の `created_at_ms` を `times` で差し替える（作業経過の時刻表示は履歴の時刻から求める）。 */
  const timed = (times: number[]) => WORK_HISTORY.map((event, i) => ({ ...event, created_at_ms: times[i] }));
  const WORK_TIMES = [0, 1_000, 2_000, 3_000, 30_000, 40_000, 100_000, 137_000, 140_000, 141_000];

  it("連続する思考・ツールを既定で折りたたみ、履歴の時刻から作業時間とエラー件数を示し、展開すると全カードを時系列で表示する", async () => {
    await mount("claude-cli", { events: timed(WORK_TIMES) });
    const toggle = await screen.findByRole("button", { name: /2分15秒作業しました/ });
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(toggle.textContent).toContain("エラー 1");
    expect(toggle.querySelector(".nx-collapsible-chevron")!.getAttribute("data-open")).toBe("false");
    const region = document.getElementById(toggle.getAttribute("aria-controls")!)!;
    expect(region.getAttribute("data-open")).toBe("false");
    expect(region.getAttribute("aria-hidden")).toBe("true");
    expect(region.hasAttribute("inert")).toBe(true);
    expect(document.querySelector(".work-group-body")).toBeNull();
    expect(screen.getByText("結果です")).toBeTruthy();

    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(toggle.querySelector(".nx-collapsible-chevron")!.getAttribute("data-open")).toBe("true");
    expect(region.getAttribute("data-open")).toBe("true");
    expect(region.hasAttribute("inert")).toBe(false);
    const body = document.querySelector<HTMLElement>(".work-group-body")!;
    expect(body.querySelector(".thought-body")).toBeNull();
    expect(body.querySelector(".tool-body")).toBeNull();
    expect([...body.querySelectorAll(".tool-name")].map((el) => el.textContent)).toEqual(["Bash", "Read"]);

    fireEvent.click(within(body).getByRole("button", { name: "思考プロセス" }));
    expect(body.querySelector(".thought-body")!.textContent).toBe("まず構成を確認する");
    fireEvent.click(within(body).getByRole("button", { name: /Read/ }));
    expect(body.textContent).toContain("README の内容");
  });

  it("思考・ツールカードは details を使わずボタンと Collapsible で開閉し、閉じても DOM を保つ", () => {
    const parts = [
      { kind: "thought" as const, text: "方針を考える" },
      { kind: "tool" as const, callId: "c1" },
    ];
    render(
      <WorkProgressGroup
        parts={parts}
        toolCalls={{ c1: { callId: "c1", toolName: "Bash", argumentsJson: '{"cmd":"ls"}', output: "out", status: "ok" } }}
        live={false}
      />,
    );
    expect(document.querySelector("details, summary")).toBeNull();
    fireEvent.click(screen.getByRole("button"));
    const thoughtToggle = screen.getByRole("button", { name: "思考プロセス" });
    const toolToggle = screen.getByRole("button", { name: /Bash/ });
    for (const toggle of [thoughtToggle, toolToggle]) {
      expect(toggle.getAttribute("aria-expanded")).toBe("false");
      fireEvent.click(toggle);
      expect(toggle.getAttribute("aria-expanded")).toBe("true");
      fireEvent.click(toggle);
      expect(toggle.getAttribute("aria-expanded")).toBe("false");
      const region = document.getElementById(toggle.getAttribute("aria-controls")!)!;
      expect(region.classList.contains("nx-collapsible")).toBe(true);
      expect(region.getAttribute("data-open")).toBe("false");
    }
    expect(document.querySelector(".thought-body")!.textContent).toBe("方針を考える");
    expect(document.querySelector(".tool-body")!.textContent).toContain("out");
  });

  const toolCall = (status: ToolCallView["status"], argumentsJson = "{}", summary?: string) => ({
    c1: { callId: "c1", toolName: "Bash", argumentsJson, output: "", status, summary },
  });
  const TOOL_PARTS = [{ kind: "tool" as const, callId: "c1" }];

  it.each(["ok", "error", "cancelled"] as const)(
    "実行中のツールカードは開いて表示し、%s になると未操作なら閉じ、手動の開閉は維持する",
    (status) => {
      const view = render(<WorkProgressGroup parts={TOOL_PARTS} toolCalls={toolCall("running")} live />);
      const toggle = screen.getByRole("button", { name: /^Bash/ });
      expect(toggle.getAttribute("aria-expanded")).toBe("true");
      view.rerender(<WorkProgressGroup parts={TOOL_PARTS} toolCalls={toolCall(status)} live />);
      expect(toggle.getAttribute("aria-expanded")).toBe("false");

      fireEvent.click(toggle);
      view.rerender(<WorkProgressGroup parts={TOOL_PARTS} toolCalls={toolCall(status)} live={false} />);
      expect(toggle.getAttribute("aria-expanded")).toBe("true");
    },
  );

  it("実行中に手動で閉じたツールカードは、出力の追加や完了後も閉じたままにする", () => {
    const view = render(<WorkProgressGroup parts={TOOL_PARTS} toolCalls={toolCall("running")} live />);
    const toggle = screen.getByRole("button", { name: /^Bash/ });
    fireEvent.click(toggle);
    const { c1 } = toolCall("running");
    view.rerender(<WorkProgressGroup parts={TOOL_PARTS} toolCalls={{ c1: { ...c1, output: "out" } }} live />);
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    view.rerender(<WorkProgressGroup parts={TOOL_PARTS} toolCalls={toolCall("ok")} live />);
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
  });

  it.each([
    ["既存の要約を優先する", '{"command":"ls"}', "一覧を取得", "一覧を取得"],
    ["説明をコマンドより優先する", '{"command":"ls","description":"一覧"}', undefined, "一覧"],
    ["空白だけの値を飛ばして 1 行にする", '{"description":" ","command":"cd a\\n  ls"}', undefined, "cd a ls"],
    ["80 文字で省略する", JSON.stringify({ path: "a".repeat(81) }), undefined, `${"a".repeat(80)}…`],
    ["対象フィールドが無ければ出さない", '{"cmd":"ls"}', undefined, undefined],
    ["不正な JSON では出さない", '{"command":', undefined, undefined],
    ["null では出さない", "null", undefined, undefined],
  ])("折りたたんだツールカードの要約: %s", (_, argumentsJson, summary, expected) => {
    render(<WorkProgressGroup parts={TOOL_PARTS} toolCalls={toolCall("ok", argumentsJson, summary)} live />);
    expect(document.querySelector(".tool-card .tool-summary")?.textContent).toBe(expected);
  });

  it("最新の思考だけを開き、後続のツールが届くと 1 行プレビューを残して閉じる", () => {
    const thoughts = [
      { kind: "thought" as const, text: "最初の\n  思考" },
      ...TOOL_PARTS,
      { kind: "thought" as const, text: "最新の思考" },
    ];
    const view = render(<WorkProgressGroup parts={thoughts} toolCalls={toolCall("ok")} live />);
    const toggles = screen.getAllByRole("button", { name: "思考プロセス" });
    const expanded = () => toggles.map((toggle) => toggle.getAttribute("aria-expanded"));
    expect(expanded()).toEqual(["false", "true"]);
    const preview = toggles[0].querySelector(".tool-summary")!;
    expect(preview.textContent).toBe("最初の 思考");
    expect(preview.getAttribute("aria-hidden")).toBe("true");
    expect(toggles[1].querySelector(".tool-summary")).toBeNull();

    const c2 = { ...toolCall("running").c1, callId: "c2" };
    view.rerender(
      <WorkProgressGroup parts={[...thoughts, { kind: "tool", callId: "c2" }]} toolCalls={{ ...toolCall("ok"), c2 }} live />,
    );
    expect(expanded()).toEqual(["false", "false"]);
    expect(toggles[1].querySelector(".tool-summary")!.textContent).toBe("最新の思考");
  });

  it("手動で開いた思考は後続のツールやターン完了後も開いたままにする", () => {
    const thought = { kind: "thought" as const, text: "考える" };
    const view = render(<WorkProgressGroup parts={[thought]} toolCalls={{}} live />);
    const toggle = screen.getByRole("button", { name: "思考プロセス" });
    fireEvent.click(toggle);
    fireEvent.click(toggle);
    view.rerender(<WorkProgressGroup parts={[thought, ...TOOL_PARTS]} toolCalls={toolCall("running")} live />);
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    view.rerender(<WorkProgressGroup parts={[thought, ...TOOL_PARTS]} toolCalls={toolCall("ok")} live={false} />);
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
  });

  /** 履歴より後の `seq_id` を持つライブイベント。 */
  const live = (seqId: number, event: NormalizedAgentEvent): WsServerEnvelope => ({
    seq_id: seqId,
    timestamp_ms: Date.now(),
    event: { type: "agent_event", session_id: "s1", event },
  });

  it("実行中の末尾作業区間はパルスと経過秒数・ツール件数・最新ツール名を開いて表示し、ターン完了で閉じる", async () => {
    const { store } = await mount("claude-cli", {
      overrides: { status: "running" },
      events: timed(WORK_TIMES.map((ms) => Date.now() - 14_000 + ms / 1_000)).slice(0, 4),
    });
    const toggle = await screen.findByRole("button", { name: /^作業中 1\d秒（ツール 1 件・Bash）/ });
    expect(toggle.querySelector(".work-pulse")).toBeTruthy();
    expect(toggle.getAttribute("aria-expanded")).toBe("true");

    act(() => store.onEnvelope(live(20, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" })));
    expect(toggle.querySelector(".work-pulse")).toBeNull();
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(toggle.textContent).toMatch(/1\d秒作業しました/);
  });

  /** ツールの完了を待たずに本文が流れた、実行中ターンの履歴。 */
  const backgroundToolEvents = () =>
    [
      persisted(1, { kind: "user_message", turn_id: "t1", content: "ビルドして" }),
      persisted(2, { kind: "turn_started", turn_id: "t1" }),
      persisted(3, { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "Bash", arguments_json: "{}" }),
      persisted(4, { kind: "tool_call_requested", turn_id: "t1", call_id: "c2", tool_name: "Read", arguments_json: "{}" }),
      persisted(5, { kind: "tool_call_completed", turn_id: "t1", call_id: "c2", is_error: false }),
      persisted(6, { kind: "tool_call_output_delta", turn_id: "t1", call_id: "c1", delta: "compiling" }),
      persisted(7, { kind: "text_delta", turn_id: "t1", delta: "ビルドを待っています" }),
    ].map((event) => ({ ...event, created_at_ms: Date.now() - 5_000 }));

  it("本文が続いても実行中ツールを含む作業区間は開いたまま実行中ツール名と出力を示し、ターン完了で閉じる", async () => {
    const { store } = await mount("claude-cli", { overrides: { status: "running" }, events: backgroundToolEvents() });
    const toggle = await screen.findByRole("button", { name: /^作業中 \d+秒（ツール 2 件・Bash）/ });
    const region = document.getElementById(toggle.getAttribute("aria-controls")!)!;
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(region.hasAttribute("inert")).toBe(false);
    act(() => store.onEnvelope(live(20, { kind: "tool_call_output_delta", turn_id: "t1", call_id: "c1", delta: " done" })));
    expect(region.textContent).toContain("compiling done");

    act(() => store.onEnvelope(live(21, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" })));
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(toggle.textContent).toContain("作業しました");
  });

  it("実行中ツールで作業区間がライブのままでも本文が続いた思考は閉じ、メッセージの一括開閉後も個別の状態を保つ", async () => {
    const thought = { ...persisted(6, { kind: "thought_delta", turn_id: "t1", delta: "結果を待つ" }), created_at_ms: Date.now() };
    const { store } = await mount("claude-cli", {
      overrides: { status: "running" },
      events: [...backgroundToolEvents().slice(0, 3), thought],
    });
    const toggle = await screen.findByRole("button", { name: "思考プロセス" });
    const tool = screen.getByRole("button", { name: /^Bash/ });
    expect(toggle.getAttribute("aria-expanded")).toBe("true");

    act(() => store.onEnvelope(live(20, { kind: "text_delta", turn_id: "t1", delta: "待っています" })));
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(tool.getAttribute("aria-expanded")).toBe("true");

    fireEvent.click(toggle);
    fireEvent.click(tool);
    const header = document.querySelector<HTMLElement>(".agent-header")!;
    const assistant = document.querySelector<HTMLElement>('[data-role="assistant"]')!;
    fireEvent.click(within(header).getByRole("button", { name: "すべて折りたたむ" }));
    expect(assistant.dataset.collapsed).toBe("true");
    fireEvent.click(within(header).getByRole("button", { name: "すべて展開" }));
    expect(assistant.dataset.collapsed).toBeUndefined();
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(tool.getAttribute("aria-expanded")).toBe("false");
  });

  it("作業区間を手動で開閉した後は自動開閉より手動の状態を優先する", async () => {
    const { store } = await mount("claude-cli", { overrides: { status: "running" }, events: backgroundToolEvents() });
    const toggle = await screen.findByRole("button", { name: /^作業中 / });
    fireEvent.click(toggle);
    act(() => store.onEnvelope(live(20, { kind: "tool_call_output_delta", turn_id: "t1", call_id: "c1", delta: " done" })));
    expect(toggle.getAttribute("aria-expanded")).toBe("false");

    fireEvent.click(toggle);
    act(() => store.onEnvelope(live(21, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" })));
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
  });

  it("idle でも次ターン返信型の質問だけを回答待ちとし、他の未完了ツールと区別する", async () => {
    await mount("claude-cli", {
      overrides: { status: "idle" },
      events: [
        persisted(1, { kind: "turn_started", turn_id: "t1" }),
        persisted(2, { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "Bash", arguments_json: "{}" }),
        persisted(3, { kind: "tool_call_requested", turn_id: "t1", call_id: "c2", tool_name: "acp:ask_question", arguments_json: "{}" }),
        persisted(4, { kind: "text_delta", turn_id: "t1", delta: "確認してください" }),
        persisted(5, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
      ],
      handlers: {
        "attention.list": () => ({
          items: [{
            attention_id: "a1",
            workspace_id: "w1",
            session_id: "s1",
            turn_id: "t1",
            kind: "clarification_question",
            status: "pending",
            title: "確認",
            payload_json: JSON.stringify({ reply_as_turn: true, tool_call_id: "c2" }),
            options: [],
            blocked_downstream_count: 0,
            created_at_ms: 3,
          }],
        }),
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: "回答待ち（ツール 2 件）" }));
    expect(screen.getByRole("button", { name: /^Bash.*未完了/ })).toBeTruthy();
    expect(screen.getByRole("button", { name: /^acp:ask_question.*回答待ち/ })).toBeTruthy();
  });

  it("ツール要求の後に本文が流れても回答待ち表示を維持する", async () => {
    await mount("claude-cli", {
      overrides: { status: "running" },
      events: backgroundToolEvents(),
      handlers: {
        "attention.list": () => ({
          items: [
            {
              attention_id: "a1",
              workspace_id: "w1",
              session_id: "s1",
              turn_id: "t1",
              kind: "tool_approval",
              status: "pending",
              title: "Bash の実行承認",
              options: [],
              blocked_downstream_count: 0,
              created_at_ms: 1,
            },
          ],
        }),
      },
    });
    expect(await screen.findByRole("button", { name: "回答待ち（ツール 2 件）" })).toBeTruthy();
    expect(document.querySelector(".work-pulse")).toBeNull();
  });

  it.each(["error", "stopped", "idle"] as const)(
    "turn_finished が欠落していてもセッションが %s なら作業中タイマーを動かさず、残ったツールを終了表示にする",
    async (status) => {
      const intervals = vi.spyOn(globalThis, "setInterval");
      await mount("claude-cli", { overrides: { status }, events: backgroundToolEvents() });
      await waitFor(() => expect(document.querySelector(".work-group-toggle")).not.toBeNull());
      const workGroupToggle = document.querySelector(".work-group-toggle")!;
      expect(document.querySelector(".work-pulse")).toBeNull();
      expect(workGroupToggle.getAttribute("aria-expanded")).toBe("false");
      expect(document.querySelector(".timeline")!.textContent).not.toContain("作業中");
      expect(intervals.mock.calls.filter(([, delay]) => delay === 1000)).toEqual([]);

      fireEvent.click(workGroupToggle);
      const badges = () => [...document.querySelectorAll(".tool-card .tool-badge")].map((el) => el.textContent);
      expect(badges()).toEqual(["キャンセル済み", "成功"]);
    },
  );

  it("イベント時刻があれば完了後の作業時間を表示し、英語 UI では Worked for 表記にする", async () => {
    let timeline: SessionTimeline = emptyTimeline();
    const events = WORK_HISTORY.map((e) => e.event);
    const times = [0, 1_000, 2_000, 3_000, 30_000, 40_000, 100_000, 137_000, 140_000, 141_000];
    events.forEach((event, i) => (timeline = applyAgentEvent(timeline, i + 1, event, times[i])));
    const turn = timeline.turns.t1;
    expect(turn).toMatchObject({ startedAtMs: 1_000, finishedAtMs: 141_000 });
    const [work, text] = groupTurnParts(turn.parts as AssistantTurnPart[]);
    expect(text).toMatchObject({ kind: "text", text: "結果です" });
    if (work.kind !== "work") throw new Error("work segment expected");
    expect(work.parts.map((part) => part.kind)).toEqual(["thought", "tool", "tool"]);

    const view = render(<WorkProgressGroup parts={work.parts} toolCalls={turn.toolCalls} live={false} />);
    expect(view.container.textContent).toContain("2分15秒作業しました");
    await act(() => i18n.changeLanguage("en"));
    try {
      expect(view.container.textContent).toContain("Worked for 2m 15s");
    } finally {
      await act(() => i18n.changeLanguage("ja"));
    }
    view.rerender(<WorkProgressGroup parts={work.parts.slice(0, 1)} toolCalls={turn.toolCalls} live={false} />);
    expect(view.container.textContent).toContain("0秒作業しました");
  });

  it("並列ツールの作業時間は最も遅く完了した断片の時刻で数える", () => {
    const parts = [
      { kind: "tool" as const, callId: "a", startedAtMs: 0, updatedAtMs: 90_000 },
      { kind: "tool" as const, callId: "b", startedAtMs: 1_000, updatedAtMs: 5_000 },
      { kind: "thought" as const, text: "考える" },
    ];
    const call = (callId: string) => ({ callId, toolName: callId, argumentsJson: "{}", output: "", status: "ok" as const });
    const view = render(
      <WorkProgressGroup parts={parts} toolCalls={{ a: call("a"), b: call("b") }} live={false} fallbackFinishedAtMs={10_000} />,
    );
    expect(view.container.textContent).toContain("1分30秒作業しました");
    view.rerender(<WorkProgressGroup parts={parts.slice(2)} toolCalls={{}} live={false} fallbackStartedAtMs={0} fallbackFinishedAtMs={10_000} />);
    expect(view.container.textContent).toContain("10秒作業しました");
  });

  it("思考とツールの React キーを名前空間で分け、callId が数値文字列でも衝突警告を出さない", () => {
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    const parts = [
      { kind: "thought" as const, text: "一つ目" },
      { kind: "tool" as const, callId: "0" },
    ];
    render(
      <WorkProgressGroup
        parts={parts}
        toolCalls={{ "0": { callId: "0", toolName: "Bash", argumentsJson: "{}", output: "", status: "ok" } }}
        live={false}
      />,
    );
    fireEvent.click(screen.getByRole("button"));
    expect(document.querySelectorAll(".work-group-body > *")).toHaveLength(2);
    expect(errors.mock.calls.some((args) => String(args[0]).includes("same key"))).toBe(false);
  });

  it("turn_id 付き・なしの使用量報告が混在しても最後に報告された値をコンテキスト占有量にする", () => {
    let timeline = emptyTimeline();
    timeline = applyAgentEvent(timeline, 1, { kind: "turn_started", turn_id: "t1" });
    timeline = applyAgentEvent(timeline, 2, { kind: "usage_reported", input_tokens: 1_000, output_tokens: 1 });
    timeline = applyAgentEvent(timeline, 3, { kind: "usage_reported", turn_id: "t1", input_tokens: 2_000, output_tokens: 2 });
    expect(latestContextUsage(timeline)?.usedTokens).toBe(2_000);
    timeline = applyAgentEvent(timeline, 4, { kind: "usage_reported", input_tokens: 3_000, output_tokens: 3 });
    expect(latestContextUsage(timeline)?.usedTokens).toBe(3_000);
  });

  it("最新ターンのキャッシュ込み入力をコンテキスト占有量とし、累計では数えない", () => {
    let timeline = emptyTimeline();
    timeline = applyAgentEvent(timeline, 1, { kind: "usage_reported", turn_id: "t1", input_tokens: 5_000, output_tokens: 10 });
    timeline = applyAgentEvent(timeline, 2, {
      kind: "usage_reported",
      turn_id: "t2",
      input_tokens: 1_000,
      output_tokens: 20,
      cached_input_tokens: 80_000,
      cache_creation_input_tokens: 3_200,
    });
    expect(latestContextUsage(timeline)).toEqual({
      usedTokens: 84_200,
      inputTokens: 1_000,
      cachedInputTokens: 80_000,
      cacheCreationInputTokens: 3_200,
      outputTokens: 20,
    });
    expect(latestContextUsage(emptyTimeline())).toBeNull();
  });

  it.each([
    [84_200, "42%", "normal"],
    [160_000, "80%", "attention"],
    [179_000, "90%", "error"],
    [185_000, "93%", "error"],
  ])("コンテキスト %i トークンをヘッダとコンポーザに %s のリングゲージで表示する", async (cached, percent, level) => {
    await mount("claude-cli", {
      overrides: { model_override: "claude-opus-4-6" },
      events: [
        ...HISTORY,
        persisted(5, { kind: "usage_reported", turn_id: "t1", input_tokens: 0, output_tokens: 9, cached_input_tokens: cached }),
      ],
    });
    await waitFor(() => expect(document.querySelectorAll(".context-usage")).toHaveLength(2));
    const header = document.querySelector<HTMLElement>(".agent-header .context-usage")!;
    expect(header.dataset.level).toBe(level);
    expect(header.textContent).toContain(percent);
    expect(header.querySelector("svg.context-ring")).toBeTruthy();
    expect(header.title).toContain("入力 0 / 出力 9 トークン");
    expect(document.querySelector(".composer-actions .context-usage")).toBeTruthy();
  });

  it("上限不明のモデルでは % を出さずトークン数だけ表示し、未報告なら表示しない", async () => {
    await mount("claude-cli", {
      overrides: { model_override: "my-model" },
      events: [...HISTORY, persisted(5, { kind: "usage_reported", turn_id: "t1", input_tokens: 84_200, output_tokens: 9 })],
    });
    const indicator = await waitFor(() => document.querySelector<HTMLElement>(".agent-header .context-usage")!);
    expect(indicator.textContent).toBe("コンテキスト 84.2k tok");
    expect(indicator.querySelector("svg")).toBeNull();
    cleanup();

    await mount("claude-cli", { overrides: { model_override: "claude-opus-4-6" }, events: HISTORY });
    await screen.findByRole("heading", { name: "要約" });
    expect(document.querySelector(".context-usage")).toBeNull();
  });

  it("ヘッダにモデル表示名と推論レベルを表示する", async () => {
    await mount("claude-cli", { overrides: { model_override: "claude-opus-4-6", reasoning_effort: "high" } });
    expect(document.querySelector(".agent-sub")!.textContent).toContain("Claude Code · Claude Opus 4.6 · High");
    const badge = document.querySelector<HTMLElement>(".agent-header [data-model-effort-badge]")!;
    expect(badge.querySelector(".agent-model-badge-name")!.textContent).toBe("Claude Opus 4.6");
    const effort = badge.querySelector<HTMLElement>(".agent-model-badge-effort")!;
    expect(effort.textContent).toBe("High");
    expect(effort.dataset.reasoning).toBe("high");
    expect(badge.title).toBe("Claude Code · Claude Opus 4.6 · 思考レベル: High");
    const trigger = document.querySelector<HTMLElement>(".nx-model-picker-trigger")!;
    expect(trigger.querySelector(".nx-model-picker-label")!.textContent).toBe("Claude Opus 4.6");
  });

  it("内蔵ハーネスの provider::model 接頭辞や停止済みセッションでもヘッダとピッカーが整合する", async () => {
    await mount("nexum-harness", {
      overrides: { status: "stopped", model_override: "vertex::gemini-2.5-pro", reasoning_effort: "low" },
    });
    const badge = document.querySelector<HTMLElement>(".agent-header [data-model-effort-badge]")!;
    expect(badge.querySelector(".agent-model-badge-name")!.textContent).toBe("Gemini 2.5 Pro");
    expect(badge.querySelector(".agent-model-badge-effort")!.textContent).toBe("Low");
    const trigger = document.querySelector<HTMLButtonElement>(".nx-model-picker-trigger")!;
    expect(trigger.disabled).toBe(true);
    expect(trigger.querySelector(".nx-model-picker-label")!.textContent).toBe("Gemini 2.5 Pro");
    expect(trigger.title).toBe("Gemini 2.5 Pro · 思考レベル: Low");
  });

  it("モデル・推論レベル未指定で既定値が不明ならヘッダとピッカーにドライバー既定と Default を常に示す", async () => {
    await mount("claude-cli", { handlers: { "provider.connections.list": () => ({ providers: [], checked_at_ms: 1 }) } });
    const badge = document.querySelector<HTMLElement>(".agent-header [data-model-effort-badge]")!;
    expect(badge.querySelector(".agent-model-badge-name")!.textContent).toBe("Claude Code（既定）");
    const effort = badge.querySelector<HTMLElement>(".agent-model-badge-effort")!;
    expect(effort.textContent).toBe("Default");
    expect(effort.classList.contains("is-default")).toBe(true);
    const trigger = document.querySelector<HTMLElement>(".nx-model-picker-trigger")!;
    expect(trigger.querySelector(".nx-model-picker-label")!.textContent).toBe("Claude Code（既定）");
    expect(trigger.querySelector(".nx-model-picker-reasoning-pill")!.textContent).toBe("Default");
  });

  it("モデル・推論レベル未指定でも CLI の既定モデルと既定推論レベルを具体名で示す", async () => {
    const claude = connection("claude-cli", "claude-cli", ["Opus 5.5", "Sonnet 5.5"], {
      default_model_id: "claude-sonnet-5-5",
      default_reasoning_effort: "medium",
    });
    await mount("claude-cli", {
      handlers: { "provider.connections.list": () => ({ providers: [claude, ...CONNECTIONS.slice(1)], checked_at_ms: 1 }) },
    });
    const badge = document.querySelector<HTMLElement>(".agent-header [data-model-effort-badge]")!;
    await waitFor(() => expect(badge.querySelector(".agent-model-badge-name")!.textContent).toBe("Sonnet 5.5"));
    const effort = badge.querySelector<HTMLElement>(".agent-model-badge-effort")!;
    expect(effort.textContent).toBe("Medium");
    expect(effort.classList.contains("is-default")).toBe(true);
    expect(effort.dataset.reasoning).toBe("default");
    expect(badge.title).toBe("Claude Code · Sonnet 5.5（既定） · 思考レベル: Medium（既定）");
    const trigger = modelTrigger();
    expect(trigger.querySelector(".nx-model-picker-label")!.textContent).toBe("Sonnet 5.5");
    expect(trigger.querySelector(".nx-model-picker-reasoning-pill")!.textContent).toBe("Medium");
  });

  it("アクセス権ピッカーで 5 段階を表示し、選択すると session.update で即時保存する", async () => {
    let current = session("s1", "claude-cli");
    const { callsOf } = await mount("claude-cli", {
      handlers: {
        "session.update": (params) => {
          current = { ...current, permission_mode: (params as { permission_mode: SessionSummary["permission_mode"] }).permission_mode };
          return current;
        },
      },
    });
    const trigger = screen.getByRole("button", { name: "アクセス権: 承認必須" });
    expect(trigger.getAttribute("aria-haspopup")).toBe("listbox");
    fireEvent.click(trigger);
    const options = within(screen.getByRole("listbox", { name: "アクセス権" })).getAllByRole("option");
    expect(options.map((el) => el.getAttribute("data-mode"))).toEqual(["approval_required", "auto_edit", "auto", "full_access", "plan"]);
    expect(options[0].getAttribute("aria-selected")).toBe("true");
    expect(options[3].textContent).toContain("信頼できる環境でのみ使用してください");

    fireEvent.click(options[3]);
    expect(screen.queryByRole("listbox")).toBeNull();
    await waitFor(() =>
      expect(callsOf("session.update")[0]).toEqual({
        session_id: "s1",
        update_project: false,
        update_model: false,
        update_reasoning_effort: false,
        update_permission_mode: true,
        permission_mode: "full_access",
      }),
    );
    const updated = await screen.findByRole("button", { name: "アクセス権: 完全アクセス" });
    expect(updated.closest(".nx-permission-picker")!.getAttribute("data-mode")).toBe("full_access");

    fireEvent.click(updated);
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(screen.queryByRole("listbox")).toBeNull();
  });

  it("アクセス権の保存に失敗したときは安全化したエラーを表示する", async () => {
    await mount("claude-cli", {
      handlers: {
        "session.update": () => {
          throw Object.assign(new Error("secret /home/user/path"), { code: "internal" });
        },
      },
    });
    fireEvent.click(screen.getByRole("button", { name: "アクセス権: 承認必須" }));
    fireEvent.click(screen.getByRole("option", { name: /計画のみ/ }));
    await waitFor(() => expect(document.querySelector(".composer .form-error")).toBeTruthy());
    expect(document.querySelector(".composer .form-error")!.textContent).not.toContain("/home/user/path");
  });

  it("ワークスペースなし（Scratch）のセッションはヘッダに一時パスではなく「ワークスペースなし」を表示する", async () => {
    await mount("claude-cli", {
      overrides: { target: { kind: "local", working_dir: "/tmp/nexum-scratch-123" } },
      handlers: {
        "workspace.list": () => ({
          workspaces: [
            { workspace_id: "w1", name: "scratch", root_path: "/tmp/nexum-scratch-123", is_git_repo: false, is_scratch: true, created_at_ms: 1, updated_at_ms: 1 },
          ],
        }),
      },
    });
    const sub = await waitFor(() => {
      const el = document.querySelector<HTMLElement>(".agent-sub")!;
      expect(el.textContent).toContain("ワークスペースなし");
      return el;
    });
    expect(sub.textContent).not.toContain("/tmp/nexum-scratch-123");
  });

  it("分割ペインで削除済み・不在のセッションでもペインを閉じられる", async () => {
    const actions = { canClose: true, onClosePane: vi.fn() };
    await mountPanel(
      { "harness.list": () => ({ harnesses: [], providers: [] }), "glossary.settings.get": () => ({ annotations_enabled: false }) },
      <AgentSessionPanel sessionId="gone" onTitle={() => {}} paneActions={actions} />,
    );
    const frame = document.querySelector<HTMLElement>(".nx-pane-frame")!;
    expect(frame.querySelector(".panel-placeholder")!.textContent).toBe("このセッションは存在しません。");
    fireEvent.click(within(frame.querySelector<HTMLElement>(".nx-pane-header")!).getByRole("button", { name: "ペインを閉じる" }));
    expect(actions.onClosePane).toHaveBeenCalledTimes(1);
    cleanup();

    await mountPanel(
      { "harness.list": () => ({ harnesses: [], providers: [] }), "glossary.settings.get": () => ({ annotations_enabled: false }) },
      <AgentSessionPanel sessionId="gone" onTitle={() => {}} />,
    );
    expect(document.querySelector(".nx-pane-frame")).toBeNull();
    expect(document.querySelector(".panel-placeholder")).toBeTruthy();
  });

  it("ペインヘッダに分割ボタンを出さず、閉じるボタンは canClose の時だけ出す", async () => {
    const onClosePane = vi.fn();
    await mount("claude-cli", { paneActions: { canClose: true, onClosePane } });
    const header = document.querySelector<HTMLElement>(".agent-header")!;
    expect(within(header).queryByRole("button", { name: "右に分割" })).toBeNull();
    expect(within(header).queryByRole("button", { name: "下に分割" })).toBeNull();
    fireEvent.click(within(header).getByRole("button", { name: "ペインを閉じる" }));
    expect(onClosePane).toHaveBeenCalledTimes(1);
    cleanup();

    await mount("claude-cli", { paneActions: { canClose: false, onClosePane } });
    expect(document.querySelector(".agent-header .pane-actions")).toBeNull();
  });

  it("送信エラー・セッションエラーの内部値をサニタイズして表示する", async () => {
    const { prompt, emit } = await mount("claude-cli", {
      handlers: {
        "session.send_turn": () => {
          throw new Error("internal_error: sqlx::Error at /home/dev/nexum/db.rs:12:3");
        },
      },
    });
    fireEvent.change(prompt, { target: { value: "送信" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    const alert = await screen.findByRole("alert");
    await waitFor(() => expect(alert.textContent).toBe(i18n.t("error.generic")));

    emit({
      type: "agent_event",
      session_id: "s1",
      event: { kind: "session_error", code: "driver_unavailable", message: "spawn failed: C:\\tools\\agent.exe" },
    });
    emit({ type: "agent_event", session_id: "s1", event: { kind: "session_error", code: "boom", message: "unknown variant `x`" } });
    const notices = await waitFor(() => {
      const found = [...document.querySelectorAll<HTMLElement>(".inline-notice[data-tone='error']")];
      expect(found).toHaveLength(2);
      return found;
    });
    expect(notices.map((n) => n.textContent)).toEqual([i18n.t("error.driver_unavailable"), i18n.t("error.generic")]);
  });

  it.each([
    ["unauthorized", "recovery.openProviderSettings", "openProviderSettings"],
    ["driver_unavailable", "recovery.openProviderSettings", "openProviderSettings"],
    ["peer_unavailable", "recovery.openPeerGroupSettings", "openPeerGroupSettings"],
    ["not_found", "recovery.rebindWorkspace", "openRebindWorkspace"],
  ] as const)("送信失敗 %s ではエラー横に文脈に応じた復旧ボタンを出す", async (code, label, action) => {
    const shellActions = {
      openFile: vi.fn(),
      openUrl: vi.fn(),
      openLocalHtml: vi.fn(),
      registerGlossaryTerm: vi.fn(),
      openProviderSettings: vi.fn(),
      openPeerGroupSettings: vi.fn(),
      openRebindWorkspace: vi.fn(),
    } satisfies SessionRecoveryShellActions;
    const { prompt } = await mount("claude-cli", {
      shellActions,
      handlers: {
        "session.send_turn": () => {
          throw new DaemonRpcError({ code, message: "failed" });
        },
      },
    });
    fireEvent.change(prompt, { target: { value: "送信" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    const actions = await waitFor(() => {
      const el = document.querySelector<HTMLElement>(`.nx-recovery-actions[data-recovery-code='${code}']`);
      expect(el).toBeTruthy();
      return el as HTMLElement;
    });
    fireEvent.click(within(actions).getByRole("button", { name: i18n.t(label) }));
    if (action === "openRebindWorkspace") expect(shellActions.openRebindWorkspace).toHaveBeenCalledWith("w1");
    else expect(shellActions[action]).toHaveBeenCalled();
  });

  it("紐づけたワークツリーが一覧から消えたらバナーを出し、1 クリックでワークスペースルートへ戻す", async () => {
    const { store, callsOf } = await mount("claude-cli", {
      overrides: { worktree_path: "/w/.worktrees/gone", target: { kind: "local", working_dir: "/w/.worktrees/gone" } },
      handlers: {
        "workspace.list": () => ({
          workspaces: [{ workspace_id: "w1", name: "repo", root_path: "/w", is_git_repo: true, created_at_ms: 1, updated_at_ms: 1 }],
        }),
        "worktree.list": () => ({ worktrees: [{ path: "/w", is_main: true, is_bare: false, is_detached: false }] }),
        "session.update": () => session("s1", "claude-cli", { target: { kind: "local", working_dir: "/w" } }),
      },
    });
    await act(() => store.refreshWorktrees("w1"));
    const banner = await waitFor(() => {
      const el = document.querySelector<HTMLElement>("[data-worktree-missing]");
      expect(el).toBeTruthy();
      return el as HTMLElement;
    });
    fireEvent.click(within(banner).getByRole("button", { name: i18n.t("worktreeMissing.resetAction") }));
    await waitFor(() => expect(document.querySelector("[data-worktree-missing]")).toBeNull());
    expect(callsOf("session.update")).toEqual([
      { session_id: "s1", update_project: false, update_model: false, update_reasoning_effort: false, clear_worktree_path: true },
    ]);
  });

  it("ワークツリーのパスは区切り文字とドライブの大小文字を無視して照合し、誤ってバナーを出さない", async () => {
    const { store } = await mount("claude-cli", {
      overrides: { worktree_path: "C:\\w\\.worktrees\\Feat", target: { kind: "local", working_dir: "C:\\w\\.worktrees\\Feat" } },
      handlers: {
        "workspace.list": () => ({
          workspaces: [{ workspace_id: "w1", name: "repo", root_path: "C:\\w", is_git_repo: true, created_at_ms: 1, updated_at_ms: 1 }],
        }),
        "worktree.list": () => ({
          worktrees: [
            { path: "C:/w", is_main: true, is_bare: false, is_detached: false },
            { path: "c:/w/.worktrees/Feat/", is_main: false, is_bare: false, is_detached: false },
          ],
        }),
      },
    });
    await act(() => store.refreshWorktrees("w1"));
    expect(store.getState().worktreesByWorkspace.w1).toHaveLength(2);
    expect(document.querySelector("[data-worktree-missing]")).toBeNull();
  });

  it("ワークツリー一覧の取得前はバナーを出さない", async () => {
    await mount("claude-cli", {
      overrides: { worktree_path: "/w/.worktrees/gone", target: { kind: "local", working_dir: "/w/.worktrees/gone" } },
      handlers: {
        "workspace.list": () => ({
          workspaces: [{ workspace_id: "w1", name: "repo", root_path: "/w", is_git_repo: true, created_at_ms: 1, updated_at_ms: 1 }],
        }),
      },
    });
    expect(document.querySelector("[data-worktree-missing]")).toBeNull();
  });

  it("元の送信失敗が解消すると回復操作のエラーも消える", async () => {
    let sendFails = true;
    const { prompt } = await mount("claude-cli", {
      shellActions: {
        openFile: vi.fn(),
        openUrl: vi.fn(),
        openLocalHtml: vi.fn(),
        registerGlossaryTerm: vi.fn(),
        openPeerGroupSettings: vi.fn(),
      },
      handlers: {
        "session.send_turn": () => {
          if (sendFails) throw new DaemonRpcError({ code: "peer_unavailable", message: "failed" });
          return { session_id: "s1", turn_id: "t2" };
        },
        "peer_group.reconnect": () => {
          throw new DaemonRpcError({ code: "peer_unavailable", message: "still down" });
        },
      },
    });
    fireEvent.change(prompt, { target: { value: "送信" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    const actions = await waitFor(() => {
      const el = document.querySelector<HTMLElement>(".nx-recovery-actions[data-recovery-code='peer_unavailable']");
      expect(el).toBeTruthy();
      return el as HTMLElement;
    });
    fireEvent.click(within(actions).getByRole("button", { name: i18n.t("recovery.reconnectPeer") }));
    await waitFor(() => expect(actions.querySelector(".form-error")).toBeTruthy());

    sendFails = false;
    fireEvent.change(prompt, { target: { value: "再送" } });
    fireEvent.keyDown(prompt, { key: "Enter" });
    await waitFor(() => expect(document.querySelector(".nx-recovery-actions")).toBeNull());
    expect(document.querySelector(".form-error")).toBeNull();
  });

  describe("RC2 アプリシェル配線", () => {
    it("コンポーザーにセッション ID を付け、入力モード切替を設定へ保存する", async () => {
      await mount("claude-cli");
      expect(document.querySelector(".composer[data-composer-session-id='s1']")).toBeTruthy();
      expect(getPromptSettings().composerInputMode).toBe("markdown_live");
      fireEvent.click(screen.getByRole("button", { name: "Raw" }));
      expect(getPromptSettings().composerInputMode).toBe("raw");
    });

    it("タイムラインのファイル参照・URL をシェル操作へスコープ付きで振り分ける", async () => {
      const shellActions: SessionShellActions = {
        openFile: vi.fn(),
        openUrl: vi.fn(),
        openLocalHtml: vi.fn(),
        registerGlossaryTerm: vi.fn(),
      };
      await mount("claude-cli", {
        shellActions,
        events: [
          persisted(1, { kind: "turn_started", turn_id: "t1" }),
          persisted(2, {
            kind: "text_delta",
            turn_id: "t1",
            delta: "`apps/web/src/main.tsx:7` を参照。詳細は https://example.com/docs",
          }),
          persisted(3, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
        ],
      });
      const inline = await waitFor(() => {
        const el = document.querySelector(".rm-inline-file-link") as HTMLElement | null;
        expect(el).toBeTruthy();
        return el as HTMLElement;
      });
      fireEvent.click(inline);
      expect(shellActions.openFile).toHaveBeenCalledWith(
        { path: "apps/web/src/main.tsx", startLine: 7 },
        { workspaceId: "w1", sessionId: "s1", workspaceRoot: "/w" },
      );
      fireEvent.click(document.querySelector("a.rm-link") as HTMLAnchorElement);
      expect(shellActions.openUrl).toHaveBeenCalledWith("https://example.com/docs");
    });

    it("引き継ぎセッションの前回モデルと外部ツール由来 Effort（xhigh 等）をモデルピッカーへ初期表示し、send_turn へ extra として正規化送信する", async () => {
      const { prompt, callsOf } = await mount("acp:codex", {
        overrides: {
          model_override: "gpt-5.4",
          reasoning_effort: "xhigh",
        },
      });
      const trigger = document.querySelector(".nx-model-picker-trigger") as HTMLButtonElement | null;
      expect(trigger).toBeTruthy();
      expect(trigger?.textContent).toContain("GPT-5.4");
      expect(trigger?.textContent?.toLowerCase()).toContain("extra");

      fireEvent.change(prompt, { target: { value: "正規化確認" } });
      fireEvent.keyDown(prompt, { key: "Enter" });
      await waitFor(() =>
        expect(callsOf("session.send_turn")).toEqual([
          { session_id: "s1", prompt: "正規化確認", reasoning_effort: "extra" },
        ]),
      );
    });

    it("末尾4件から展開し、手動スクロールの位置を保ち、切替時に旧フレームを破棄する", async () => {
      let id = 0;
      const frames = new Map<number, FrameRequestCallback>();
      vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
        frames.set(++id, callback);
        return id;
      });
      const cancel = vi.fn((key: number) => frames.delete(key));
      vi.stubGlobal("cancelAnimationFrame", cancel);
      let select!: (value: string) => void;
      function Switcher() {
        const [current, setCurrent] = useState("s1");
        select = setCurrent;
        return <AgentSessionPanel sessionId={current} onTitle={() => {}} />;
      }
      try {
        const events = Array.from({ length: 24 }, (_, i) =>
          persisted(i + 1, { kind: "user_message", turn_id: `t${i}`, content: `質問-${i}` }),
        );
        await mountPanel({
          "session.list": () => ({ sessions: [session("s1", "claude-cli"), session("s2", "claude-cli")] }),
          "session.events": () => ({ events, has_more: false }),
          "glossary.settings.get": () => ({ annotations_enabled: false }),
          "glossary.list": () => ({ entries: [] }),
        }, <Switcher />);
        await screen.findByText("質問-23");
        const count = () => document.querySelectorAll("article.turn").length;
        expect(count()).toBe(4);
        const el = document.querySelector<HTMLElement>(".timeline")!;
        Object.defineProperty(el, "scrollHeight", { get: () => count() * 200 });
        Object.defineProperty(el, "clientHeight", { value: 400 });
        el.scrollTop = 100;
        fireEvent.scroll(el);
        act(() => {
          for (const [key, callback] of [...frames]) {
            frames.delete(key);
            callback(16);
          }
        });
        expect(count()).toBe(8);
        expect(el.scrollTop).toBe(900);
        const pending = [...frames.keys()];
        expect(pending.length).toBeGreaterThan(0);
        act(() => select("s2"));
        await screen.findByText("質問-23");
        expect(count()).toBe(4);
        expect(pending.some((key) => cancel.mock.calls.some(([k]) => k === key))).toBe(true);
      } finally {
        cleanup();
        vi.unstubAllGlobals();
      }
    });

    it("単一ターンの長文を末尾から配分し、分割された略語を本文ごとに制限する", async () => {
      vi.stubGlobal("requestAnimationFrame", () => 1);
      const delta = "DRP の説明 1234567\n".repeat(31_500);
      await mount("claude-cli", {
        overrides: { project_id: "p1" },
        events: [
          persisted(1, { kind: "user_message", turn_id: "old", content: "過去" }),
          persisted(2, { kind: "user_message", turn_id: "t1", content: "質問".repeat(7000) + "末尾" }),
          persisted(3, { kind: "turn_started", turn_id: "t1" }),
          persisted(4, { kind: "text_delta", turn_id: "t1", delta }),
          persisted(5, { kind: "thought_delta", turn_id: "t1", delta: "調査" }),
          persisted(6, { kind: "text_delta", turn_id: "t1", delta }),
          persisted(7, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
        ],
        handlers: {
          "glossary.settings.get": () => ({
            annotations_enabled: true, highlight_unknown_acronyms: true, auto_extract_conversation: false,
          }),
        },
      });
      const bodies = await waitFor(() => {
        const found = document.querySelectorAll('[data-role="assistant"] .rm-body');
        expect(found).toHaveLength(2);
        return found;
      });
      expect(document.querySelectorAll("article.turn")).toHaveLength(1);
      for (const body of bodies) {
        expect(body.querySelectorAll("br").length).toBeLessThanOrEqual(199);
        await waitFor(() => expect(body.querySelectorAll(".nx-glossary-term")).toHaveLength(160));
      }
      const user = document.querySelector<HTMLElement>('[data-role="user"]')!;
      expect(user.querySelector(".rm-body")?.textContent).toHaveLength(12_000);
      fireEvent.click(within(user).getByText("全文を表示"));
      expect(user.textContent).toContain("末尾");
    });

    it("同一ターンの3つ目より前の長文を40行に収める", async () => {
      const delta = "本文\n".repeat(300);
      await mount("claude-cli", {
        events: [
          persisted(1, { kind: "turn_started", turn_id: "t1" }),
          persisted(2, { kind: "text_delta", turn_id: "t1", delta }),
          persisted(3, { kind: "thought_delta", turn_id: "t1", delta: "思考1" }),
          persisted(4, { kind: "text_delta", turn_id: "t1", delta }),
          persisted(5, { kind: "thought_delta", turn_id: "t1", delta: "思考2" }),
          persisted(6, { kind: "text_delta", turn_id: "t1", delta }),
          persisted(7, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
        ],
      });
      await waitFor(() => expect(Array.from(document.querySelectorAll(".rm-body"),
        (body) => body.querySelectorAll("br").length)).toEqual([39, 199, 199]));
    });

    it("大量行の24ターンは自動・手動の各展開を900行以内に抑える", async () => {
      const events = [];
      let seq = 1;
      for (let i = 1; i <= 24; i++) {
        const turn_id = `t${i}`;
        events.push(persisted(seq++, { kind: "user_message", turn_id, content: `質問-${i}` }));
        events.push(persisted(seq++, { kind: "turn_started", turn_id }));
        events.push(persisted(seq++, { kind: "text_delta", turn_id, delta: "12345678\n".repeat(2417) }));
        events.push(persisted(seq++, { kind: "turn_finished", turn_id, stop_reason: "completed" }));
      }
      await mount("claude-cli", { events });
      const older = await screen.findByRole("button", { name: "以前の 20 件を表示" });
      expect(document.querySelectorAll("article.turn")).toHaveLength(4);
      fireEvent.click(older);
      expect(document.querySelectorAll("article.turn")).toHaveLength(8);
    });

    it("24 件を超える会話では末尾 24 件まで自動展開し、ボタン操作で過去のターンを段階展開する", async () => {
      const events = [];
      let seq = 1;
      for (let i = 1; i <= 30; i += 1) {
        const turnId = `t${i}`;
        events.push(persisted(seq++, { kind: "user_message", turn_id: turnId, content: `質問-${i}` }));
        events.push(persisted(seq++, { kind: "turn_started", turn_id: turnId }));
        events.push(persisted(seq++, { kind: "text_delta", turn_id: turnId, delta: `回答-${i}` }));
        events.push(persisted(seq++, { kind: "turn_finished", turn_id: turnId, stop_reason: "completed" }));
      }
      await mount("claude-cli", { events });

      await screen.findByText("以前の 6 件を表示", { selector: "button" });
      const loadOlderBtn = screen.getByRole("button", { name: "以前の 6 件を表示" });
      expect(document.querySelectorAll("article.turn")).toHaveLength(24);
      expect(screen.queryByText("質問-1")).toBeNull();
      expect(screen.getByText("質問-7")).toBeTruthy();
      expect(screen.getByText("質問-30")).toBeTruthy();

      fireEvent.click(loadOlderBtn);
      expect(document.querySelectorAll("article.turn")).toHaveLength(30);
      expect(screen.getByText("質問-1")).toBeTruthy();
      expect(screen.queryByRole("button", { name: /以前の .* 件を表示/ })).toBeNull();
    });

    it("すべて折りたたみ中に過去ターンを展開すると閉じた状態で表示され、その後に届く新規ターンは開いたまま表示する", async () => {
      const events = [];
      let seq = 1;
      for (let i = 1; i <= 28; i += 1) {
        const turnId = `t${i}`;
        events.push(persisted(seq++, { kind: "user_message", turn_id: turnId, content: `質問-${i}` }));
        events.push(persisted(seq++, { kind: "turn_started", turn_id: turnId }));
        events.push(persisted(seq++, { kind: "text_delta", turn_id: turnId, delta: `回答-${i}` }));
        events.push(persisted(seq++, { kind: "turn_finished", turn_id: turnId, stop_reason: "completed" }));
      }
      const { store } = await mount("claude-cli", { events });

      const collapseAllBtn = await screen.findByRole("button", { name: "すべて折りたたむ" });
      fireEvent.click(collapseAllBtn);
      expect(screen.getByRole("button", { name: "すべて展開" })).toBeTruthy();

      // 過去 4 件を展開してもすべて閉じた状態でマウントされること。
      fireEvent.click(await screen.findByRole("button", { name: "以前の 4 件を表示" }));
      const turns = document.querySelectorAll<HTMLElement>("article.turn");
      expect(turns).toHaveLength(28);
      for (const message of turns[0].querySelectorAll<HTMLElement>(".message")) {
        expect(message.getAttribute("data-collapsed")).toBe("true");
      }

      // 一括折りたたみ後に新しく届いたターンは開いたまま表示されること。
      act(() => {
        store.onEnvelope({ seq_id: seq++, timestamp_ms: seq, event: { type: "agent_event", session_id: "s1", event: { kind: "user_message", turn_id: "t29", content: "新規質問" } } });
        store.onEnvelope({ seq_id: seq++, timestamp_ms: seq, event: { type: "agent_event", session_id: "s1", event: { kind: "turn_started", turn_id: "t29" } } });
        store.onEnvelope({ seq_id: seq++, timestamp_ms: seq, event: { type: "agent_event", session_id: "s1", event: { kind: "text_delta", turn_id: "t29", delta: "新規回答" } } });
      });
      await waitFor(() => expect(document.querySelectorAll("article.turn")).toHaveLength(29));
      const newestTurn = document.querySelectorAll<HTMLElement>("article.turn")[28];
      for (const message of newestTurn.querySelectorAll<HTMLElement>(".message")) {
        expect(message.getAttribute("data-collapsed")).toBeNull();
      }
    });

    it("非オーバーフロー時の過去展開は scrollTop=0 を維持し、上スクロール中の新規ターン到着で先頭ターンを押し出さない", async () => {
      const events = [];
      let seq = 1;
      for (let i = 1; i <= 30; i += 1) {
        const turnId = `t${i}`;
        events.push(persisted(seq++, { kind: "user_message", turn_id: turnId, content: `質問-${i}` }));
        events.push(persisted(seq++, { kind: "turn_started", turn_id: turnId }));
        events.push(persisted(seq++, { kind: "text_delta", turn_id: turnId, delta: `回答-${i}` }));
        events.push(persisted(seq++, { kind: "turn_finished", turn_id: turnId, stop_reason: "completed" }));
      }
      const { store } = await mount("claude-cli", { events });
      await screen.findByText("以前の 6 件を表示", { selector: "button" });

      const timelineEl = document.querySelector<HTMLElement>(".timeline")!;
      // 上へスクロールして末尾張り付きを解除した状態で新規ターンが届いても先頭ターン（質問-7）がアンマウントされないこと。
      Object.defineProperty(timelineEl, "scrollHeight", { configurable: true, value: 1200 });
      Object.defineProperty(timelineEl, "clientHeight", { configurable: true, value: 400 });
      timelineEl.scrollTop = 100;
      fireEvent.scroll(timelineEl);

      act(() => {
        store.onEnvelope({ seq_id: seq++, timestamp_ms: seq, event: { type: "agent_event", session_id: "s1", event: { kind: "user_message", turn_id: "t31", content: "質問-31" } } });
      });
      await waitFor(() => expect(screen.getByText("質問-31")).toBeTruthy());
      expect(screen.getByText("質問-7")).toBeTruthy();
      expect(document.querySelectorAll("article.turn")).toHaveLength(25);

      // 非オーバーフロー状態で過去展開した場合は scrollTop を末尾へ飛ばさず 0 のまま保つこと。
      Object.defineProperty(timelineEl, "scrollHeight", { configurable: true, value: 300 });
      Object.defineProperty(timelineEl, "clientHeight", { configurable: true, value: 400 });
      timelineEl.scrollTop = 0;
      fireEvent.click(screen.getByRole("button", { name: "以前の 6 件を表示" }));
      await waitFor(() => expect(screen.getByText("質問-1")).toBeTruthy());
      expect(timelineEl.scrollTop).toBe(0);
    });

    it("末尾先行ロード時は未取得 olderItemCount を合算表示し、押下で過去チャンク取得しつつ一括折りたたみと新規ターン展開を両立する", async () => {
      const olderEvents = [
        persisted(10, { kind: "user_message", turn_id: "t1", content: "過去質問-1" }),
        persisted(11, { kind: "turn_started", turn_id: "t1" }),
        persisted(12, { kind: "text_delta", turn_id: "t1", delta: "過去回答-1" }),
        persisted(13, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
        persisted(20, { kind: "user_message", turn_id: "t2", content: "過去質問-2" }),
        persisted(21, { kind: "turn_started", turn_id: "t2" }),
        persisted(22, { kind: "text_delta", turn_id: "t2", delta: "過去回答-2" }),
        persisted(23, { kind: "turn_finished", turn_id: "t2", stop_reason: "completed" }),
      ];
      const recentEvents = [
        persisted(100, { kind: "user_message", turn_id: "t3", content: "最新質問-3" }),
        persisted(101, { kind: "turn_started", turn_id: "t3" }),
        persisted(102, { kind: "text_delta", turn_id: "t3", delta: "最新回答-3" }),
        persisted(103, { kind: "turn_finished", turn_id: "t3", stop_reason: "completed" }),
      ];
      const { store, callsOf } = await mount("claude-cli", {
        handlers: {
          "session.events": (params) => {
            const p = params as { before_seq_id?: number };
            if (p.before_seq_id === 100) {
              return { events: olderEvents, has_more: false, oldest_seq_id: 10, older_item_count: 0 };
            }
            return { events: recentEvents, has_more: false, oldest_seq_id: 100, older_item_count: 2 };
          },
        },
      });

      const loadOlderBtn = await screen.findByRole("button", { name: "以前の 2 件を表示" });
      expect(document.querySelectorAll("article.turn")).toHaveLength(1);
      expect(screen.getByText("最新質問-3")).toBeTruthy();

      // すべて折りたたむ
      fireEvent.click(screen.getByRole("button", { name: "すべて折りたたむ" }));
      expect(screen.getByRole("button", { name: "すべて展開" })).toBeTruthy();

      // 過去チャンクを取得すると、先頭結合された過去 2 件は閉じた状態でマウントされる
      fireEvent.click(loadOlderBtn);
      await waitFor(() => expect(document.querySelectorAll("article.turn")).toHaveLength(3));
      expect(callsOf("session.events")).toContainEqual({
        session_id: "s1",
        before_seq_id: 100,
        tail_items: 24,
        limit: 2000,
      });
      expect(screen.queryByRole("button", { name: /以前の .* 件を表示/ })).toBeNull();
      const turnsAfterOlder = document.querySelectorAll<HTMLElement>("article.turn");
      for (const message of turnsAfterOlder[0].querySelectorAll<HTMLElement>(".message")) {
        expect(message.getAttribute("data-collapsed")).toBe("true");
      }
      for (const message of turnsAfterOlder[1].querySelectorAll<HTMLElement>(".message")) {
        expect(message.getAttribute("data-collapsed")).toBe("true");
      }

      // その後に届く新規ライブターンは開いたまま表示される
      act(() => {
        store.onEnvelope({
          seq_id: 104,
          timestamp_ms: 104,
          event: { type: "agent_event", session_id: "s1", event: { kind: "user_message", turn_id: "t4", content: "新規質問-4" } },
        });
        store.onEnvelope({
          seq_id: 105,
          timestamp_ms: 105,
          event: { type: "agent_event", session_id: "s1", event: { kind: "turn_started", turn_id: "t4" } },
        });
        store.onEnvelope({
          seq_id: 106,
          timestamp_ms: 106,
          event: { type: "agent_event", session_id: "s1", event: { kind: "text_delta", turn_id: "t4", delta: "新規回答-4" } },
        });
      });
      await waitFor(() => expect(document.querySelectorAll("article.turn")).toHaveLength(4));
      const newestTurn = document.querySelectorAll<HTMLElement>("article.turn")[3];
      for (const message of newestTurn.querySelectorAll<HTMLElement>(".message")) {
        expect(message.getAttribute("data-collapsed")).toBeNull();
      }
    });

    it("手元の未表示アイテムがある場合は先にローカル展開し、出し切った後に loadOlderSessionEvents でリモート過去チャンクを取得する", async () => {
      const recentEvents: PersistedSessionEvent[] = [];
      let seq = 100;
      for (let i = 1; i <= 26; i += 1) {
        recentEvents.push(persisted(seq++, { kind: "user_message", turn_id: `r${i}`, content: `直近-${i}` }));
        recentEvents.push(persisted(seq++, { kind: "turn_started", turn_id: `r${i}` }));
        recentEvents.push(persisted(seq++, { kind: "text_delta", turn_id: `r${i}`, delta: `直近回答-${i}` }));
        recentEvents.push(persisted(seq++, { kind: "turn_finished", turn_id: `r${i}`, stop_reason: "completed" }));
      }
      const olderEvents = [
        persisted(10, { kind: "user_message", turn_id: "old1", content: "リモート過去-1" }),
        persisted(11, { kind: "turn_started", turn_id: "old1" }),
        persisted(12, { kind: "text_delta", turn_id: "old1", delta: "リモート過去回答-1" }),
        persisted(13, { kind: "turn_finished", turn_id: "old1", stop_reason: "completed" }),
      ];
      const { callsOf } = await mount("claude-cli", {
        handlers: {
          "session.events": (params) => {
            const p = params as { before_seq_id?: number };
            if (p.before_seq_id === 100) {
              return { events: olderEvents, has_more: false, oldest_seq_id: 10, older_item_count: 0 };
            }
            return { events: recentEvents, has_more: false, oldest_seq_id: 100, older_item_count: 1 };
          },
        },
      });

      // ローカル未表示 2 件 + リモート未取得 1 件 = 3 件
      const firstBtn = await screen.findByRole("button", { name: "以前の 3 件を表示" });
      expect(callsOf("session.events")).toHaveLength(1);

      // 1 回目の押下では手元の 2 件をローカル展開（リモート RPC はまだ呼ばない）
      fireEvent.click(firstBtn);
      expect(document.querySelectorAll("article.turn")).toHaveLength(26);
      expect(callsOf("session.events")).toHaveLength(1);
      const secondBtn = screen.getByRole("button", { name: "以前の 1 件を表示" });

      // 2 回目の押下でリモート過去チャンクを取得
      fireEvent.click(secondBtn);
      await waitFor(() => expect(document.querySelectorAll("article.turn")).toHaveLength(27));
      expect(callsOf("session.events")).toHaveLength(2);
      expect(screen.getByText("リモート過去-1")).toBeTruthy();
      expect(screen.queryByRole("button", { name: /以前の .* 件を表示/ })).toBeNull();
    });

    it("質問の回答待ち中はヘッダと作業経過を「作業中」にせず「回答待ち / 要対応」とし、回答後に作業中へ戻す", async () => {
      const baseMs = Date.now() - 12_000;
      const events = [
        { ...persisted(1, { kind: "user_message", turn_id: "t1", content: "確認して" }), created_at_ms: baseMs },
        { ...persisted(2, { kind: "turn_started", turn_id: "t1" }), created_at_ms: baseMs },
        { ...persisted(3, { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "AskUserQuestion", arguments_json: "{}" }), created_at_ms: baseMs },
        {
          ...persisted(4, { kind: "attention_required", turn_id: "t1", attention_id: "att_q1", reason: "question", title: "仕様を確認しますか？" }),
          created_at_ms: baseMs + 500,
        },
      ];
      const { store } = await mount("claude-cli", {
        overrides: { status: "running", last_turn_started_at_ms: baseMs },
        events,
      });

      act(() => {
        store.onEnvelope({
          seq_id: 10,
          timestamp_ms: baseMs + 600,
          event: {
            type: "attention_created",
            item: {
              attention_id: "att_q1",
              workspace_id: "w1",
              session_id: "s1",
              turn_id: "t1",
              kind: "clarification_question",
              status: "pending",
              title: "仕様を確認しますか？",
              options: [],
              blocked_downstream_count: 0,
              created_at_ms: baseMs + 600,
            },
          },
        });
      });

      await waitFor(() => expect(screen.getByRole("button", { name: "回答待ち（ツール 1 件）" })).toBeTruthy());
      const workGroup = document.querySelector<HTMLElement>(".work-group")!;
      expect(workGroup.getAttribute("data-waiting")).toBe("true");
      expect(workGroup.getAttribute("data-live")).toBe("false");
      expect(workGroup.querySelector(".work-pulse")).toBeNull();
      expect(document.querySelector('[data-timing="running"]')).toBeNull();
      expect(document.querySelector(".agent-header .tone-badge")?.textContent).toBe("要対応");

      // 回答後は同一ターン内でも即座に作業中へ復帰する
      act(() => {
        store.onEnvelope({
          seq_id: 11,
          timestamp_ms: baseMs + 2000,
          event: {
            type: "attention_updated",
            item: {
              attention_id: "att_q1",
              workspace_id: "w1",
              session_id: "s1",
              turn_id: "t1",
              kind: "clarification_question",
              status: "resolved",
              title: "仕様を確認しますか？",
              options: [],
              blocked_downstream_count: 0,
              created_at_ms: baseMs + 600,
              resolved_at_ms: baseMs + 2000,
            },
          },
        });
      });

      await waitFor(() => expect(screen.getByRole("button", { name: /^作業中 / })).toBeTruthy());
      expect(workGroup.getAttribute("data-waiting")).toBeNull();
      expect(workGroup.getAttribute("data-live")).toBe("true");
      expect(workGroup.querySelector(".work-pulse")).not.toBeNull();
      expect(document.querySelector('[data-timing="running"]')).not.toBeNull();
      expect(document.querySelector(".agent-header .tone-badge")?.textContent).toBe("実行中");
    });

    it("接続先ピアセッションでも peerAttentions の未処理要対応を検知して「回答待ち / 要対応」を表示する", async () => {
      const baseMs = Date.now() - 12_000;
      const remoteSession = session("peer::pc_b::s9", "codex", {
        workspace_id: "peer::pc_b::w9",
        status: "running",
        last_turn_started_at_ms: baseMs,
      });
      const events: PersistedSessionEvent[] = [
        { seq_id: 1, session_id: remoteSession.session_id, created_at_ms: baseMs, event: { kind: "user_message", turn_id: "t1", content: "リモート確認" } },
        { seq_id: 2, session_id: remoteSession.session_id, created_at_ms: baseMs, event: { kind: "turn_started", turn_id: "t1" } },
        {
          seq_id: 3,
          session_id: remoteSession.session_id,
          created_at_ms: baseMs,
          event: { kind: "tool_call_requested", turn_id: "t1", call_id: "c1", tool_name: "AskUserQuestion", arguments_json: "{}" },
        },
      ];
      const peerBase = peerHandlers(remoteSession);
      const { store } = await mountPanel(
        {
          ...peerBase,
          "session.list": () => ({ sessions: [] }),
          "session.events": () => ({ events, has_more: false }),
          "harness.list": () => ({ harnesses: [], providers: PROVIDERS }),
          "provider.connections.list": () => ({ providers: CONNECTIONS, checked_at_ms: 1 }),
          "glossary.settings.get": () => ({ annotations_enabled: false }),
          "glossary.list": () => ({ entries: [] }),
          "peer_group.status": () => ({
            ...peerBase["peer_group.status"](),
            peer_attentions: [
              {
                peer_id: "pc_b",
                peer_name: "Desk PC",
                item: {
                  attention_id: "peer::pc_b::att_1",
                  workspace_id: "peer::pc_b::w9",
                  session_id: remoteSession.session_id,
                  turn_id: "t1",
                  kind: "clarification_question",
                  status: "pending",
                  title: "リモート環境の確認",
                  options: [],
                  blocked_downstream_count: 0,
                  created_at_ms: baseMs + 500,
                },
              },
            ],
          }),
        },
        <AgentSessionPanel sessionId={remoteSession.session_id} onTitle={() => {}} />,
      );

      await waitFor(() => expect(screen.getByRole("button", { name: "回答待ち（ツール 1 件）" })).toBeTruthy());
      expect(document.querySelector('[data-timing="running"]')).toBeNull();
      expect(document.querySelector(".agent-header .tone-badge")?.textContent).toBe("要対応");

      act(() => {
        store.onEnvelope({
          seq_id: 20,
          timestamp_ms: baseMs + 2000,
          event: {
            type: "attention_updated",
            item: {
              attention_id: "peer::pc_b::att_1",
              workspace_id: "peer::pc_b::w9",
              session_id: remoteSession.session_id,
              turn_id: "t1",
              kind: "clarification_question",
              status: "resolved",
              title: "リモート環境の確認",
              options: [],
              blocked_downstream_count: 0,
              created_at_ms: baseMs + 500,
              resolved_at_ms: baseMs + 2000,
            },
          },
        });
      });

      await waitFor(() => expect(screen.getByRole("button", { name: /^作業中 / })).toBeTruthy());
      expect(document.querySelector(".agent-header .tone-badge")?.textContent).toBe("実行中");
    });
  });

  describe("大量ツール・巨大引数の描画最適化", () => {
    it("WorkProgressGroup は 40 件超のパーツで末尾 40 件のみを初期描画し、80 件単位で段階展開する", () => {
      const total = 130;
      const parts: Extract<AssistantTurnPart, { kind: "thought" | "tool" }>[] = [];
      const toolCalls: Record<string, ToolCallView> = {};
      for (let i = 0; i < total; i++) {
        const callId = `c${i}`;
        parts.push({ kind: "tool", callId });
        toolCalls[callId] = {
          callId,
          toolName: `Tool${i}`,
          argumentsJson: "{}",
          output: "",
          status: "ok",
        };
      }

      render(<WorkProgressGroup parts={parts} toolCalls={toolCalls} live={false} />);
      fireEvent.click(document.querySelector(".work-group-toggle")!);

      const body = document.querySelector<HTMLElement>(".work-group-body")!;
      const renderedNames = () => [...body.querySelectorAll(".tool-name")].map((el) => el.textContent);
      const loadOlderBtn = () => body.querySelector<HTMLButtonElement>('[data-load-older-work-parts="true"]');

      expect(renderedNames()).toHaveLength(40);
      expect(renderedNames()[0]).toBe("Tool90");
      expect(renderedNames()[39]).toBe("Tool129");
      expect(loadOlderBtn()?.textContent).toBe("以前の 90 件を表示");

      fireEvent.click(loadOlderBtn()!);
      expect(renderedNames()).toHaveLength(120);
      expect(renderedNames()[0]).toBe("Tool10");
      expect(loadOlderBtn()?.textContent).toBe("以前の 10 件を表示");

      fireEvent.click(loadOlderBtn()!);
      expect(renderedNames()).toHaveLength(130);
      expect(renderedNames()[0]).toBe("Tool0");
      expect(loadOlderBtn()).toBeNull();
    });

    it("WorkProgressGroup は 40 件以下のパーツでは段階展開ボタンを出さず全件描画する", () => {
      const parts = Array.from({ length: 40 }, (_, i) => ({ kind: "tool" as const, callId: `c${i}` }));
      const toolCalls: Record<string, ToolCallView> = {};
      for (let i = 0; i < 40; i++) {
        toolCalls[`c${i}`] = { callId: `c${i}`, toolName: `Tool${i}`, argumentsJson: "{}", output: "", status: "ok" };
      }

      render(<WorkProgressGroup parts={parts} toolCalls={toolCalls} live={false} />);
      fireEvent.click(document.querySelector(".work-group-toggle")!);

      expect(document.querySelectorAll(".work-group-body .tool-name")).toHaveLength(40);
      expect(document.querySelector('[data-load-older-work-parts="true"]')).toBeNull();
    });

    it("summarizeArguments は 16 KB 超の巨大 JSON でも優先順・エスケープ・末尾フォールバックを保って要約する", () => {
      const largeBody = "x".repeat(20_000);
      const parseSpy = vi.spyOn(JSON, "parse");

      // 先頭スライスに優先キーがある場合は巨大 JSON 全文を JSON.parse せず高速抽出する
      const headFast = JSON.stringify({
        command: "ls",
        description: "先頭\n  \"説明\"",
        content: largeBody,
      });
      expect(summarizeArguments(headFast)).toBe('先頭 "説明"');
      expect(parseSpy.mock.calls.every(([arg]) => (arg as string).length < 4_096)).toBe(true);

      parseSpy.mockClear();
      // 先頭 4096 文字以内にキーが無い場合は従来通り JSON.parse へフォールバックする
      const tailFallback = JSON.stringify({
        content: largeBody,
        path: "/tail/file.ts",
      });
      expect(summarizeArguments(tailFallback)).toBe("/tail/file.ts");
      expect(parseSpy).toHaveBeenCalledWith(tailFallback);

      // 不正な巨大 JSON は空文字を返す
      expect(summarizeArguments(`{"content":"${largeBody}`)).toBe("");
      parseSpy.mockRestore();
    });
  });

  describe("セッション切替時の添付ドラフト保持と ObjectURL 解放", () => {
    it("セッション切替でアンマウント・再マウントしても未送信の添付ファイルと画像プレビューを保持し、送信完了時に revokeObjectURL する", async () => {
      let urlSeq = 0;
      const createObjectURL = vi.fn(() => `blob:preview-${++urlSeq}`);
      const revokeObjectURL = vi.fn();
      vi.stubGlobal("URL", Object.assign(URL, { createObjectURL, revokeObjectURL }));

      const { prompt, callsOf, view } = await mount("claude-cli", {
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

      const fileInput = screen.getByLabelText("ファイルを添付", { selector: "input" }) as HTMLInputElement;
      const image = new File([new Uint8Array([137, 80, 78, 71])], "shot.png", { type: "image/png" });
      const text = new File(["memo"], "notes.txt", { type: "text/plain" });
      fireEvent.change(fileInput, { target: { files: [image, text] } });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(2));
      expect(document.querySelector("img.nx-attachment-thumb")?.getAttribute("src")).toBe("blob:preview-1");

      // 別セッションへ切り替わってパネルがアンマウントされてもプレビュー URL を解放しない
      view.unmount();
      expect(revokeObjectURL).not.toHaveBeenCalled();

      // 同じセッションを再マウントすると添付ファイル・画像プレビューがそのまま復元される
      const remounted = await mount("claude-cli", {
        handlers: {
          "session.send_turn": () => ({}),
        },
      });
      expect(screen.getByRole("button", { name: "shot.png" })).toBeTruthy();
      expect(screen.getByText("notes.txt")).toBeTruthy();
      expect(document.querySelector("img.nx-attachment-thumb")?.getAttribute("src")).toBe("blob:preview-1");

      fireEvent.change(remounted.prompt, { target: { value: "確認して" } });
      fireEvent.click(screen.getByRole("button", { name: "送信" }));
      await waitFor(() =>
        expect(remounted.callsOf("session.send_turn")).toEqual([
          {
            session_id: "s1",
            prompt: "確認して",
            attachments: [
              { source: "staged", attachment_id: "att-shot.png" },
              { source: "staged", attachment_id: "att-notes.txt" },
            ],
          },
        ]),
      );
      await waitFor(() => expect(revokeObjectURL).toHaveBeenCalledWith("blob:preview-1"));
      expect(revokeObjectURL).toHaveBeenCalledTimes(1);
    });

    it("同一インスタンスの sessionId 切替中も進行中のステージング結果を元のセッションへ保持し、別セッションへ混線しない", async () => {
      let urlSeq = 0;
      const createObjectURL = vi.fn(() => `blob:switch-${++urlSeq}`);
      const revokeObjectURL = vi.fn();
      vi.stubGlobal("URL", Object.assign(URL, { createObjectURL, revokeObjectURL }));

      const staging = deferred<{
        attachment_id: string;
        kind: "image";
        display_name: string;
        staged_path: string;
        byte_length: number;
      }>();
      let switchSession!: (id: string) => void;
      function Switcher() {
        const [id, setId] = useState("s1");
        switchSession = setId;
        return <AgentSessionPanel sessionId={id} onTitle={() => {}} />;
      }

      const { callsOf } = await mountPanel(
        {
          "driver.list": () => ({
            drivers: [{ driver_id: "claude-cli", display_name: "Claude Code", capabilities: {}, availability: { available: true } }],
          }),
          "session.list": () => ({ sessions: [session("s1", "claude-cli"), session("s2", "claude-cli")] }),
          "session.events": () => ({ events: [], has_more: false }),
          "session.stage_attachment": () => staging.promise,
          "harness.list": () => ({ harnesses: [], providers: PROVIDERS }),
          "provider.connections.list": () => ({ providers: CONNECTIONS, checked_at_ms: 1 }),
          "glossary.settings.get": () => ({ annotations_enabled: false }),
          "glossary.list": () => ({ entries: [] }),
        },
        <Switcher />,
      );

      const image = new File([new Uint8Array([137, 80, 78, 71])], "s1-shot.png", { type: "image/png" });
      fireEvent.change(screen.getByLabelText("ファイルを添付", { selector: "input" }), { target: { files: [image] } });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(1));
      expect(screen.getByRole("button", { name: "s1-shot.png" })).toBeTruthy();

      // ステージング完了前に同一インスタンスで s2 へ切り替える
      act(() => switchSession("s2"));
      expect(screen.queryByRole("button", { name: "s1-shot.png" })).toBeNull();
      expect(revokeObjectURL).not.toHaveBeenCalled();

      // s2 表示中に s1 のステージングが完了しても s2 に表示されない
      await act(async () => {
        staging.resolve({
          attachment_id: "att-s1-shot",
          kind: "image",
          display_name: "s1-shot.png",
          staged_path: "/data/s1-shot.png",
          byte_length: 4,
        });
      });
      expect(screen.queryByRole("button", { name: "s1-shot.png" })).toBeNull();

      // s1 に戻すと完了済みの添付とプレビューが表示され、送信可能になっている
      act(() => switchSession("s1"));
      expect(screen.getByRole("button", { name: "s1-shot.png" })).toBeTruthy();
      expect(document.querySelector("img.nx-attachment-thumb")?.getAttribute("src")).toBe("blob:switch-1");
      expect(document.querySelector(".nx-attachment-status")).toBeNull();
    });

    it("ステージング中に個別削除した添付は完了・失敗後も復活せず、セッション削除時もプレビュー URL を解放して復活させない", async () => {
      let urlSeq = 0;
      const createObjectURL = vi.fn(() => `blob:del-${++urlSeq}`);
      const revokeObjectURL = vi.fn();
      vi.stubGlobal("URL", Object.assign(URL, { createObjectURL, revokeObjectURL }));

      const firstStaging = deferred<unknown>();
      const secondStaging = deferred<unknown>();
      let stageIndex = 0;
      const { callsOf, emit } = await mount("claude-cli", {
        handlers: {
          "session.stage_attachment": () => (stageIndex++ === 0 ? firstStaging.promise : secondStaging.promise),
        },
      });

      const fileInput = screen.getByLabelText("ファイルを添付", { selector: "input" }) as HTMLInputElement;
      const img1 = new File([new Uint8Array([137, 80, 78, 71])], "cancel-me.png", { type: "image/png" });
      fireEvent.change(fileInput, { target: { files: [img1] } });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(1));

      // ステージング完了前に個別削除する
      fireEvent.click(screen.getByRole("button", { name: "cancel-me.png を削除" }));
      expect(screen.queryByRole("button", { name: "cancel-me.png" })).toBeNull();
      expect(revokeObjectURL).toHaveBeenCalledWith("blob:del-1");

      // 後からステージングが失敗しても復活・エラー表示されない
      await act(async () => firstStaging.reject(new Error("late failure")));
      expect(screen.queryByRole("button", { name: "cancel-me.png" })).toBeNull();
      expect(screen.queryByRole("alert")).toBeNull();

      // 別ファイルをステージング中にセッション削除された場合も解放され復活しない
      const img2 = new File([new Uint8Array([137, 80, 78, 71])], "session-del.png", { type: "image/png" });
      fireEvent.change(fileInput, { target: { files: [img2] } });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(2));
      emit({ type: "session_deleted", session_id: "s1", workspace_id: "w1" });
      expect(revokeObjectURL).toHaveBeenCalledWith("blob:del-2");

      await act(async () =>
        secondStaging.resolve({
          attachment_id: "att-late",
          kind: "image",
          display_name: "session-del.png",
          staged_path: "/data/session-del.png",
          byte_length: 4,
        }),
      );
      expect(revokeObjectURL).toHaveBeenCalledTimes(2);
    });

    it("待機キュー投入・再編集ではプレビュー URL を維持し、背景でのキュー消化または取消で確実に revokeObjectURL する", async () => {
      let urlSeq = 0;
      const createObjectURL = vi.fn(() => `blob:queue-${++urlSeq}`);
      const revokeObjectURL = vi.fn();
      vi.stubGlobal("URL", Object.assign(URL, { createObjectURL, revokeObjectURL }));

      const { prompt, callsOf, emit, view } = await mount("claude-cli", {
        overrides: { status: "running" },
        handlers: {
          "driver.list": () => ({
            drivers: [
              {
                driver_id: "claude-cli",
                display_name: "Claude Code",
                capabilities: { supports_mid_turn_steer: false },
                availability: { available: true },
              },
            ],
          }),
          "session.stage_attachment": (params) => {
            const p = params as { file_name: string };
            return {
              attachment_id: `att-${p.file_name}`,
              kind: "image",
              display_name: p.file_name,
              staged_path: `/data/${p.file_name}`,
              byte_length: 4,
            };
          },
        },
      });

      const fileInput = screen.getByLabelText("ファイルを添付", { selector: "input" }) as HTMLInputElement;
      const img = new File([new Uint8Array([137, 80, 78, 71])], "queued.png", { type: "image/png" });
      fireEvent.change(fileInput, { target: { files: [img] } });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(1));

      // 実行中にキューへ投入してもプレビュー URL は保持される
      fireEvent.change(prompt, { target: { value: "あとで送る" } });
      fireEvent.keyDown(prompt, { key: "Enter" });
      const queue = screen.getByRole("region", { name: "待機キュー (1)" });
      expect(revokeObjectURL).not.toHaveBeenCalled();

      // キューから編集へ戻してもプレビュー URL が維持される
      fireEvent.click(within(queue).getByRole("button", { name: "編集" }));
      expect(screen.queryByRole("region", { name: "待機キュー (1)" })).toBeNull();
      expect(prompt.value).toBe("あとで送る");
      expect(document.activeElement).toBe(prompt);
      expect([prompt.selectionStart, prompt.selectionEnd]).toEqual([prompt.value.length, prompt.value.length]);
      expect(document.querySelector("img.nx-attachment-thumb")?.getAttribute("src")).toBe("blob:queue-1");
      expect(revokeObjectURL).not.toHaveBeenCalled();

      // 再度キューへ投入し、パネルをアンマウントした後にターン完了で自動消化されると解放される
      fireEvent.keyDown(prompt, { key: "Enter" });
      view.unmount();
      expect(revokeObjectURL).not.toHaveBeenCalled();

      emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } });
      await waitFor(() =>
        expect(callsOf("session.send_turn")).toEqual([
          {
            session_id: "s1",
            prompt: "あとで送る",
            attachments: [{ source: "staged", attachment_id: "att-queued.png" }],
          },
        ]),
      );
      await waitFor(() => expect(revokeObjectURL).toHaveBeenCalledWith("blob:queue-1"));
      expect(revokeObjectURL).toHaveBeenCalledTimes(1);
    });
  });

  describe("セッション切替時のタイムラインスクロール位置保持", () => {
    function makeTurnEvents(sessionId: string, count: number): PersistedSessionEvent[] {
      const events: PersistedSessionEvent[] = [];
      let seq = 1;
      for (let i = 1; i <= count; i += 1) {
        const turnId = `t${i}`;
        events.push({ seq_id: seq++, session_id: sessionId, created_at_ms: seq, event: { kind: "user_message", turn_id: turnId, content: `${sessionId}:質問-${i}` } });
        events.push({ seq_id: seq++, session_id: sessionId, created_at_ms: seq, event: { kind: "turn_started", turn_id: turnId } });
        events.push({ seq_id: seq++, session_id: sessionId, created_at_ms: seq, event: { kind: "text_delta", turn_id: turnId, delta: `${sessionId}:回答-${i}` } });
        events.push({ seq_id: seq++, session_id: sessionId, created_at_ms: seq, event: { kind: "turn_finished", turn_id: turnId, stop_reason: "completed" } });
      }
      return events;
    }

    function setScrollMetrics(el: HTMLElement, scrollHeight: number, clientHeight: number, scrollTop?: number) {
      Object.defineProperty(el, "scrollHeight", { configurable: true, value: scrollHeight });
      Object.defineProperty(el, "clientHeight", { configurable: true, value: clientHeight });
      if (scrollTop !== undefined) el.scrollTop = scrollTop;
    }

    async function mountSessionSwitcher(
      eventsBySession: Record<string, PersistedSessionEvent[]>,
      remountOnSwitch: boolean,
    ) {
      let switchSession!: (id: string) => void;
      function Switcher() {
        const [id, setId] = useState("s1");
        switchSession = setId;
        return remountOnSwitch ? (
          <AgentSessionPanel key={id} sessionId={id} onTitle={() => {}} />
        ) : (
          <AgentSessionPanel sessionId={id} onTitle={() => {}} />
        );
      }
      const mounted = await mountPanel(
        {
          "driver.list": () => ({
            drivers: [{ driver_id: "claude-cli", display_name: "Claude Code", capabilities: {}, availability: { available: true } }],
          }),
          "session.list": () => ({
            sessions: Object.keys(eventsBySession).map((id) => session(id, "claude-cli")),
          }),
          "session.events": (params) => {
            const id = (params as { session_id: string }).session_id;
            const evs = eventsBySession[id] ?? [];
            return { session_id: id, events: evs, has_more: false, next_after_seq_id: evs.at(-1)?.seq_id ?? 0 };
          },
          "harness.list": () => ({ harnesses: [], providers: PROVIDERS }),
          "provider.connections.list": () => ({ providers: CONNECTIONS, checked_at_ms: 1 }),
          "glossary.settings.get": () => ({ annotations_enabled: false }),
          "glossary.list": () => ({ entries: [] }),
        },
        <Switcher />,
      );
      return { ...mounted, switchSession };
    }

    it.each([
      { label: "同一インスタンスの sessionId prop 変更", remountOnSwitch: false },
      { label: "コンポーネント再マウント", remountOnSwitch: true },
    ])("$label で途中位置までスクロールしたセッションへ復帰すると元の scrollTop と表示範囲が復元される", async ({ remountOnSwitch }) => {
      const { switchSession } = await mountSessionSwitcher(
        {
          s1: makeTurnEvents("s1", 30),
          s2: makeTurnEvents("s2", 6),
        },
        remountOnSwitch,
      );

      await screen.findByRole("button", { name: "以前の 6 件を表示" });
      expect(document.querySelectorAll("article.turn")).toHaveLength(24);
      const timelineBefore = document.querySelector<HTMLElement>(".timeline")!;
      setScrollMetrics(timelineBefore, 1600, 400, 260);
      fireEvent.scroll(timelineBefore);

      // 別セッションへ切り替えると末尾表示になる
      act(() => switchSession("s2"));
      await screen.findByText("s2:質問-6");
      const timelineS2 = document.querySelector<HTMLElement>(".timeline")!;
      setScrollMetrics(timelineS2, 900, 400, 900);
      fireEvent.scroll(timelineS2);

      // 元のセッションへ戻すと scrollTop と 24 件の表示範囲がそのまま復元される
      act(() => switchSession("s1"));
      await screen.findByText("s1:質問-7");
      const timelineAfter = document.querySelector<HTMLElement>(".timeline")!;
      expect(timelineAfter.scrollTop).toBe(260);
      expect(document.querySelectorAll("article.turn")).toHaveLength(24);
      expect(screen.queryByText("s1:質問-6")).toBeNull();
      expect(screen.getByRole("button", { name: "以前の 6 件を表示" })).toBeTruthy();
    });

    it("loadOlderItems で過去アイテムを展開した状態の往復で展開済み範囲と位置が維持される", async () => {
      const { switchSession } = await mountSessionSwitcher(
        {
          s1: makeTurnEvents("s1", 30),
          s2: makeTurnEvents("s2", 4),
        },
        true,
      );

      const loadOlderBtn = await screen.findByRole("button", { name: "以前の 6 件を表示" });
      const timelineEl = document.querySelector<HTMLElement>(".timeline")!;
      setScrollMetrics(timelineEl, 1200, 400, 120);
      fireEvent.scroll(timelineEl);

      // 過去 6 件を展開し、展開後の途中位置に留める
      fireEvent.click(loadOlderBtn);
      await screen.findByText("s1:質問-1");
      expect(document.querySelectorAll("article.turn")).toHaveLength(30);
      setScrollMetrics(timelineEl, 1800, 400, 340);
      fireEvent.scroll(timelineEl);

      // 別セッションへ切り替えて戻る
      act(() => switchSession("s2"));
      await screen.findByText("s2:質問-4");
      act(() => switchSession("s1"));
      await screen.findByText("s1:質問-1");

      const timelineAfter = document.querySelector<HTMLElement>(".timeline")!;
      expect(document.querySelectorAll("article.turn")).toHaveLength(30);
      expect(screen.queryByRole("button", { name: /以前の .* 件を表示/ })).toBeNull();
      expect(timelineAfter.scrollTop).toBe(340);
    });

    it("非表示中に新規イベントが到着した場合、途中閲覧中セッションは位置を維持し末尾滞在セッションは最新末尾へ追従する", async () => {
      const { switchSession, store } = await mountSessionSwitcher(
        {
          s1: makeTurnEvents("s1", 30),
          s2: makeTurnEvents("s2", 6),
        },
        false,
      );

      // s1 は途中位置までスクロール（stickToBottom = false）
      await screen.findByRole("button", { name: "以前の 6 件を表示" });
      const timelineEl = document.querySelector<HTMLElement>(".timeline")!;
      setScrollMetrics(timelineEl, 1600, 400, 220);
      fireEvent.scroll(timelineEl);

      // s2 は末尾に滞在（stickToBottom = true）
      act(() => switchSession("s2"));
      await screen.findByText("s2:質問-6");
      setScrollMetrics(timelineEl, 800, 400, 800);
      fireEvent.scroll(timelineEl);

      // s1 が非表示の間に新規ターンが到着
      act(() => {
        store.onEnvelope({ seq_id: 201, timestamp_ms: 201, event: { type: "agent_event", session_id: "s1", event: { kind: "user_message", turn_id: "t31", content: "s1:質問-31" } } });
        store.onEnvelope({ seq_id: 202, timestamp_ms: 202, event: { type: "agent_event", session_id: "s1", event: { kind: "turn_started", turn_id: "t31" } } });
        store.onEnvelope({ seq_id: 203, timestamp_ms: 203, event: { type: "agent_event", session_id: "s1", event: { kind: "text_delta", turn_id: "t31", delta: "s1:回答-31" } } });
        store.onEnvelope({ seq_id: 204, timestamp_ms: 204, event: { type: "agent_event", session_id: "s1", event: { kind: "turn_finished", turn_id: "t31", stop_reason: "completed" } } });
      });

      // s1 に復帰すると、元の scrollTop=220 と先頭表示ターン（s1:質問-7）を維持しつつ新着分を含めて 25 件表示される
      act(() => switchSession("s1"));
      await screen.findByText("s1:質問-31");
      expect(timelineEl.scrollTop).toBe(220);
      expect(screen.getByText("s1:質問-7")).toBeTruthy();
      expect(document.querySelectorAll("article.turn")).toHaveLength(25);

      // s2 が非表示の間に新規ターンが到着し、scrollHeight が増える
      act(() => {
        store.onEnvelope({ seq_id: 205, timestamp_ms: 205, event: { type: "agent_event", session_id: "s2", event: { kind: "user_message", turn_id: "t7", content: "s2:質問-7" } } });
        store.onEnvelope({ seq_id: 206, timestamp_ms: 206, event: { type: "agent_event", session_id: "s2", event: { kind: "turn_started", turn_id: "t7" } } });
        store.onEnvelope({ seq_id: 207, timestamp_ms: 207, event: { type: "agent_event", session_id: "s2", event: { kind: "text_delta", turn_id: "t7", delta: "s2:回答-7" } } });
        store.onEnvelope({ seq_id: 208, timestamp_ms: 208, event: { type: "agent_event", session_id: "s2", event: { kind: "turn_finished", turn_id: "t7", stop_reason: "completed" } } });
      });
      setScrollMetrics(timelineEl, 1100, 400);

      // s2 に復帰すると末尾滞在のまま最新末尾（1100）へ追従する
      act(() => switchSession("s2"));
      await screen.findByText("s2:質問-7");
      expect(timelineEl.scrollTop).toBe(1100);
    });

    it("セッション削除時にスクロールスナップショットが掃除される", async () => {
      const { switchSession, emit } = await mountSessionSwitcher(
        {
          s1: makeTurnEvents("s1", 30),
          s2: makeTurnEvents("s2", 4),
        },
        false,
      );

      await screen.findByRole("button", { name: "以前の 6 件を表示" });
      const timelineEl = document.querySelector<HTMLElement>(".timeline")!;
      setScrollMetrics(timelineEl, 1600, 400, 280);
      fireEvent.scroll(timelineEl);

      // s2 へ切り替えた後に s1 を削除する
      act(() => switchSession("s2"));
      await screen.findByText("s2:質問-4");
      emit({ type: "session_deleted", session_id: "s1", workspace_id: "w1" });

      // 同 ID のセッションが再作成された場合は過去スナップショットを引き継がず末尾表示になる
      emit({ type: "session_updated", session: session("s1", "claude-cli") });
      setScrollMetrics(timelineEl, 1500, 400, 0);
      act(() => switchSession("s1"));
      await screen.findByRole("button", { name: "以前の 6 件を表示" });
      expect(timelineEl.scrollTop).toBe(1500);
    });
  });

  describe("本文が空でも添付ファイルのみで送信できる（Issue #372）", () => {
    it("画像・ファイル・フォルダを添付し本文空のまま送信ボタン・キーボードで通常送信・待機キュー投入・途中 steer が成功する", async () => {
      let stageCount = 0;
      const { prompt, callsOf, emit } = await mount("claude-cli", {
        handlers: {
          "driver.list": () => ({
            drivers: [
              {
                driver_id: "claude-cli",
                display_name: "Claude Code",
                capabilities: { supports_mid_turn_steer: true },
                availability: { available: true },
              },
            ],
          }),
          "session.stage_attachment": (params) => {
            const p = params as { file_name: string; mime_type?: string };
            stageCount += 1;
            return {
              attachment_id: `att-${stageCount}`,
              kind: p.mime_type?.startsWith("image/") ? "image" : "text_file",
              display_name: p.file_name,
              staged_path: `/data/${p.file_name}`,
              mime_type: p.mime_type,
              byte_length: 8,
            };
          },
          "fs.browse_local": () => ({
            current_path: "/work/repo/docs",
            parent_path: "/work/repo",
            entries: [],
          }),
          "session.steer": () => ({
            turn_id: "t1",
            accepted_seq_id: 2,
            delivery: "steered",
          }),
        },
      });

      const sendButton = () => screen.getByRole("button", { name: "送信" }) as HTMLButtonElement;
      const fileInput = screen.getByLabelText("ファイルを添付", { selector: "input" }) as HTMLInputElement;

      // 初期状態（本文空・添付なし）は送信不可
      expect(sendButton().disabled).toBe(true);

      // 1. 画像 + ファイルを添付し、本文空のまま送信ボタンで通常送信
      const img = new File([new Uint8Array([137, 80, 78, 71])], "shot.png", { type: "image/png" });
      const txt = new File(["hello"], "notes.txt", { type: "text/plain" });
      fireEvent.change(fileInput, { target: { files: [img, txt] } });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(2));
      await waitFor(() => expect(sendButton().disabled).toBe(false));

      fireEvent.click(sendButton());
      await waitFor(() =>
        expect(callsOf("session.send_turn")).toEqual([
          {
            session_id: "s1",
            prompt: "",
            attachments: [
              { source: "staged", attachment_id: "att-1" },
              { source: "staged", attachment_id: "att-2" },
            ],
          },
        ]),
      );

      // 2. 実行中かつ途中ステア対応セッションで、本文空 + 添付をキーボードショートカットで steer 送信
      emit({ type: "session_updated", session: session("s1", "claude-cli", { status: "running" }) });
      emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_started", turn_id: "t1" } });

      const steerFile = new File(["extra"], "steer.txt", { type: "text/plain" });
      fireEvent.change(fileInput, { target: { files: [steerFile] } });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(3));
      await waitFor(() => expect(sendButton().disabled).toBe(false));

      fireEvent.keyDown(prompt, { key: "Enter" });
      await waitFor(() =>
        expect(callsOf("session.steer")).toEqual([
          {
            session_id: "s1",
            prompt: "",
            attachments: [{ source: "staged", attachment_id: "att-3" }],
          },
        ]),
      );

      // 3. フォルダ添付のみで待機キュー投入（非ステア対応または送信中状態）
      emit({ type: "session_updated", session: session("s1", "claude-cli", { status: "idle" }) });
      emit({ type: "agent_event", session_id: "s1", event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } });

      fireEvent.click(screen.getByRole("button", { name: "フォルダを添付" }));
      const selectFolderBtn = (await screen.findByRole("button", { name: "このフォルダを選択" })) as HTMLButtonElement;
      await waitFor(() => expect(selectFolderBtn.disabled).toBe(false));
      fireEvent.click(selectFolderBtn);
      await waitFor(() => expect(sendButton().disabled).toBe(false));

      // 実行中にしてキューへ積む（supports_mid_turn_steer=true だがキュー既に存在時または非ステア時を確認するため、
      // ここでは送信ボタン押下で通常送信されることを確認）
      fireEvent.click(sendButton());
      await waitFor(() => expect(callsOf("session.send_turn")).toHaveLength(2));
      expect(callsOf("session.send_turn")[1]).toEqual({
        session_id: "s1",
        prompt: "",
        attachments: [{ source: "host_path", path: "/work/repo/docs", kind: "directory" }],
      });
    });

    it("エラー添付のみ・ステージング中は本文空で送信できない", async () => {
      const staging = deferred<unknown>();
      const { prompt, callsOf } = await mount("claude-cli", {
        handlers: {
          "session.stage_attachment": () => staging.promise,
        },
      });
      const sendButton = () => screen.getByRole("button", { name: "送信" }) as HTMLButtonElement;
      const fileInput = screen.getByLabelText("ファイルを添付", { selector: "input" }) as HTMLInputElement;

      fireEvent.change(fileInput, {
        target: { files: [new File(["data"], "broken.txt", { type: "text/plain" })] },
      });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(1));

      // ステージング中は送信不可
      expect(sendButton().disabled).toBe(true);
      fireEvent.keyDown(prompt, { key: "Enter" });
      expect(callsOf("session.send_turn")).toEqual([]);

      // ステージング失敗（エラー添付のみ）後も送信不可を維持
      await act(async () => staging.reject(new Error("stage failed")));
      await screen.findByRole("alert");
      expect(sendButton().disabled).toBe(true);
      fireEvent.keyDown(prompt, { key: "Enter" });
      expect(callsOf("session.send_turn")).toEqual([]);
    });

    it("添付のみプロンプト送信中に後続の添付のみプロンプトを待機キューへ積んでもキュー操作がロックされずファイル名が表示される", async () => {
      const firstSend = deferred<unknown>();
      let stageCount = 0;
      const { callsOf } = await mount("claude-cli", {
        handlers: {
          "session.stage_attachment": (params) => {
            const p = params as { file_name: string };
            stageCount += 1;
            return {
              attachment_id: `att-${stageCount}`,
              kind: "text_file",
              display_name: p.file_name,
              staged_path: `/data/${p.file_name}`,
              byte_length: 4,
            };
          },
          "session.send_turn": () => firstSend.promise,
        },
      });
      const sendButton = () => screen.getByRole("button", { name: "送信" }) as HTMLButtonElement;
      const fileInput = screen.getByLabelText("ファイルを添付", { selector: "input" }) as HTMLInputElement;

      // 1 件目: 添付のみで送信開始（pendingSend.prompt === ""）
      fireEvent.change(fileInput, {
        target: { files: [new File(["one"], "first.txt", { type: "text/plain" })] },
      });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(1));
      await waitFor(() => expect(sendButton().disabled).toBe(false));
      fireEvent.click(sendButton());
      await waitFor(() => expect(callsOf("session.send_turn")).toHaveLength(1));

      // 2 件目: 送信中に後続の添付のみプロンプトを待機キューへ投入（queue[0].prompt === ""）
      fireEvent.change(fileInput, {
        target: { files: [new File(["two"], "second.txt", { type: "text/plain" })] },
      });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(2));
      await waitFor(() => expect(sendButton().disabled).toBe(false));
      fireEvent.click(sendButton());

      const bar = await screen.findByRole("region", { name: "待機キュー (1)" });
      expect(within(bar).getByText("second.txt")).toBeTruthy();
      // pendingSend.prompt === "" と queue[0].prompt === "" の誤一致でロックされないこと
      expect((within(bar).getByRole("button", { name: "今すぐ反映" }) as HTMLButtonElement).disabled).toBe(false);
      expect((within(bar).getByRole("button", { name: "編集" }) as HTMLButtonElement).disabled).toBe(false);
      expect((within(bar).getByRole("button", { name: "取消" }) as HTMLButtonElement).disabled).toBe(false);

      await act(async () => firstSend.resolve({}));
    });

    it("タイムライン上の添付のみユーザー発話に余分な空本文が出ず、折りたたみ時にファイル名が表示され、空コピー・編集ボタンが抑止される", async () => {
      await mount("claude-cli", {
        events: [
          {
            seq_id: 1,
            session_id: "s1",
            created_at_ms: 1000,
            event: {
              kind: "user_message",
              turn_id: "t1",
              content: "",
              attachments: [
                {
                  attachment_id: "att-1",
                  kind: "text_file",
                  display_name: "report.md",
                  staged_path: "/data/report.md",
                  byte_length: 12,
                },
                {
                  attachment_id: "att-2",
                  kind: "text_file",
                  display_name: "data.csv",
                  staged_path: "/data/data.csv",
                  byte_length: 24,
                },
              ],
            },
          },
          { seq_id: 2, session_id: "s1", created_at_ms: 1001, event: { kind: "turn_started", turn_id: "t1" } },
          { seq_id: 3, session_id: "s1", created_at_ms: 1002, event: { kind: "text_delta", turn_id: "t1", delta: "確認しました" } },
          { seq_id: 4, session_id: "s1", created_at_ms: 1003, event: { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" } },
        ],
      });

      const userMessage = await waitFor(() => {
        const el = document.querySelector<HTMLElement>('.message[data-role="user"]');
        expect(el).toBeTruthy();
        return el!;
      });

      // 空の UserMessageBody が描画されていないこと
      expect(userMessage.querySelector(".message-body")).toBeNull();
      // 添付ファイルチップが表示されていること
      expect(within(userMessage).getByText("report.md")).toBeTruthy();
      expect(within(userMessage).getByText("data.csv")).toBeTruthy();
      // 空文字に対するコピー・編集ボタンが抑止されていること
      expect(within(userMessage).queryByRole("button", { name: "プロンプトをコピー" })).toBeNull();
      expect(within(userMessage).queryByRole("button", { name: "プロンプトを編集" })).toBeNull();

      // 折りたたみ時のプレビューに添付ファイル名一覧が表示されること
      fireEvent.click(within(userMessage).getByRole("button", { name: "あなたのメッセージを折りたたむ" }));
      const preview = userMessage.querySelector(".message-preview");
      expect(preview?.textContent).toBe("report.md, data.csv");
    });

    it("添付のみ送信失敗時に新規添付ドラフトがある場合は上書きせず、なければ元添付を復元する", async () => {
      let sending = deferred<unknown>();
      let stageCount = 0;
      const { callsOf } = await mount("claude-cli", {
        handlers: {
          "session.stage_attachment": (params) => {
            const p = params as { file_name: string };
            stageCount += 1;
            return {
              attachment_id: `att-${stageCount}`,
              kind: "text_file",
              display_name: p.file_name,
              staged_path: `/data/${p.file_name}`,
              byte_length: 4,
            };
          },
          "session.send_turn": () => sending.promise,
        },
      });

      const sendButton = () => screen.getByRole("button", { name: "送信" }) as HTMLButtonElement;
      const fileInput = screen.getByLabelText("ファイルを添付", { selector: "input" }) as HTMLInputElement;

      // 1. 新規ドラフトなし → 失敗時に元の添付が復元される
      fireEvent.change(fileInput, {
        target: { files: [new File(["a"], "orig.txt", { type: "text/plain" })] },
      });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(1));
      await waitFor(() => expect(sendButton().disabled).toBe(false));
      fireEvent.click(sendButton());

      await act(async () => sending.reject(new Error("send failed")));
      await screen.findByRole("alert");
      const composer = document.querySelector<HTMLElement>(".composer")!;
      await waitFor(() => expect(within(composer).getByText("orig.txt")).toBeTruthy());

      // 2. 送信中に新しい添付を追加した場合 → 失敗しても元の添付で上書きしない
      sending = deferred<unknown>();
      fireEvent.click(sendButton());
      fireEvent.change(fileInput, {
        target: { files: [new File(["b"], "next.txt", { type: "text/plain" })] },
      });
      await waitFor(() => expect(callsOf("session.stage_attachment")).toHaveLength(2));
      await act(async () => sending.reject(new Error("send failed again")));
      await screen.findByRole("alert");
      expect(within(composer).getByText("next.txt")).toBeTruthy();
      expect(within(composer).queryByText("orig.txt")).toBeNull();
    });

    it("resolveLinkScopeForPath が別登録済みワークスペース・Worktree を最長一致で自動解決し別実行先は混ぜない", () => {
      const wsMain = {
        workspace_id: "ws-main",
        name: "main",
        root_path: "D:\\repos\\main",
        is_git_repo: true,
        sort_order: 0,
        is_collapsed: false,
        created_at_ms: 1,
        updated_at_ms: 1,
      };
      const wsOther = {
        workspace_id: "ws-other",
        name: "other",
        root_path: "D:\\repos\\other",
        is_git_repo: true,
        sort_order: 1,
        is_collapsed: false,
        created_at_ms: 1,
        updated_at_ms: 1,
      };
      const wsNested = {
        workspace_id: "ws-nested",
        name: "nested",
        root_path: "D:\\repos\\other\\packages\\sub",
        is_git_repo: false,
        sort_order: 2,
        is_collapsed: false,
        created_at_ms: 1,
        updated_at_ms: 1,
      };
      const workspaces = {
        "ws-main": wsMain,
        "ws-other": wsOther,
        "ws-nested": wsNested,
      };
      const worktreesByWorkspace = {
        "ws-other": [
          {
            path: "D:\\worktrees\\other-feat",
            branch: "feat/x",
            head_commit: "abc",
            is_main: false,
            is_bare: false,
            is_detached: false,
          },
        ],
      };
      const peerWorkspaces = {
        "peer::p1::w1": {
          peer_id: "p1",
          peer_name: "PC1",
          workspace: {
            workspace_id: "w1",
            name: "peer-w1",
            root_path: "/srv/p1/app",
            is_git_repo: true,
            sort_order: 0,
            is_collapsed: false,
            created_at_ms: 1,
            updated_at_ms: 1,
          },
        },
        "peer::p1::w2": {
          peer_id: "p1",
          peer_name: "PC1",
          workspace: {
            workspace_id: "w2",
            name: "peer-w2",
            root_path: "/srv/p1/docs",
            is_git_repo: false,
            sort_order: 1,
            is_collapsed: false,
            created_at_ms: 1,
            updated_at_ms: 1,
          },
        },
        "peer::p2::w3": {
          peer_id: "p2",
          peer_name: "PC2",
          workspace: {
            workspace_id: "w3",
            name: "peer-w3",
            root_path: "/srv/p1/docs/sub",
            is_git_repo: false,
            sort_order: 0,
            is_collapsed: false,
            created_at_ms: 1,
            updated_at_ms: 1,
          },
        },
      };

      // 相対パスは現在セッションのスコープを維持
      expect(
        resolveLinkScopeForPath(
          "src/index.ts",
          { workspaceId: "ws-main", sessionId: "s-1", workspaceRoot: "D:\\repos\\main" },
          workspaces,
          peerWorkspaces,
          worktreesByWorkspace,
        ),
      ).toEqual({ workspaceId: "ws-main", sessionId: "s-1", workspaceRoot: "D:\\repos\\main" });

      // 別登録済み WS の最長一致（ws-nested）へ解決し sessionId を外す
      expect(
        resolveLinkScopeForPath(
          "d:/repos/other/packages/sub/README.md",
          { workspaceId: "ws-main", sessionId: "s-1", workspaceRoot: "D:\\repos\\main" },
          workspaces,
          peerWorkspaces,
          worktreesByWorkspace,
        ),
      ).toEqual({ workspaceId: "ws-nested", workspaceRoot: "D:\\repos\\other\\packages\\sub" });

      // 別登録済み WS の外部 Worktree パスも自動解決し sessionId を外す
      expect(
        resolveLinkScopeForPath(
          "D:\\worktrees\\other-feat\\src\\lib.rs",
          { workspaceId: "ws-main", sessionId: "s-1", workspaceRoot: "D:\\repos\\main" },
          workspaces,
          peerWorkspaces,
          worktreesByWorkspace,
        ),
      ).toEqual({ workspaceId: "ws-other", workspaceRoot: "D:\\worktrees\\other-feat" });

      // ピアセッションからは同一 peerId の別 WS のみ解決し、別 peerId (p2) は混同しない
      expect(
        resolveLinkScopeForPath(
          "/srv/p1/docs/sub/guide.md",
          { workspaceId: "peer::p1::w1", sessionId: "peer::p1::s1", workspaceRoot: "/srv/p1/app" },
          workspaces,
          peerWorkspaces,
          worktreesByWorkspace,
        ),
      ).toEqual({ workspaceId: "peer::p1::w2", workspaceRoot: "/srv/p1/docs" });
    });
  });
});
