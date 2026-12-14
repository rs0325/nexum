import type {
  GlossaryEntryRecord,
  GlossaryExplainResult,
  GlossarySettings,
  NormalizedAgentEvent,
  PersistedSessionEvent,
} from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import "../i18n";
import { AgentSessionPanel } from "../panels/AgentSessionPanel";
import { glossaryStoreFor } from "./glossaryStore";

const XSS_IMG = "<img src=x onerror=alert(1)>";
const XSS_SCRIPT = "<script>alert(1)</script>";
const MESSAGE = `DRP の手順を確認し、CI も通す。${XSS_IMG}${XSS_SCRIPT}`;

const SETTINGS: GlossarySettings = {
  annotations_enabled: true,
  highlight_unknown_acronyms: true,
  auto_extract_conversation: true,
  agent_enabled: true,
  driver_id: "mock",
  auto_cache: false,
  max_context_chars: 80,
  timeout_secs: 25,
  updated_at_ms: 1,
};

const DRP_ENTRY: GlossaryEntryRecord = {
  entry_id: "e1",
  scope: "workspace",
  workspace_id: "w1",
  term: "DRP",
  term_key: "DRP",
  aliases: [],
  expansion: `Disaster Recovery Plan ${XSS_IMG}`,
  summary: `災害復旧計画 ${XSS_SCRIPT}`,
  context_note: `本番 DB の復旧手順 ${XSS_IMG}`,
  category: "architecture",
  extra_senses: [],
  source: "manual",
  created_at_ms: 1,
  updated_at_ms: 1,
};

const EXPLAINED: GlossaryExplainResult = {
  term: "CI",
  term_key: "CI",
  expansion: `Continuous Integration ${XSS_SCRIPT}`,
  summary: `変更を継続的に統合して検証する ${XSS_IMG}`,
  context_note: "この会話ではテスト実行の意味",
  category: "cicd_git",
  driver_id: "mock",
  cached: false,
  input_tokens: 120,
  output_tokens: 40,
  duration_ms: 900,
};

function persisted(seqId: number, event: NormalizedAgentEvent): PersistedSessionEvent {
  return { seq_id: seqId, session_id: "s1", event, created_at_ms: seqId };
}

type ExplainMock = (params: unknown) => Promise<GlossaryExplainResult>;

async function renderPanel(
  settings: GlossarySettings = SETTINGS,
  {
    entries = [DRP_ENTRY],
    explain = vi.fn<ExplainMock>(async () => EXPLAINED),
  }: { entries?: GlossaryEntryRecord[]; explain?: ReturnType<typeof vi.fn<ExplainMock>> } = {},
) {
  const upsert = vi.fn(async (params: Record<string, unknown>) => ({ entry: { ...DRP_ENTRY, ...params, entry_id: "saved" } }));
  const handlers: Record<string, (params: never) => unknown> = {
    "workspace.list": () => ({ workspaces: [] }),
    "driver.list": () => ({ drivers: [] }),
    "session.list": () => ({
      sessions: [
        {
          session_id: "s1",
          workspace_id: "w1",
          driver_id: "mock",
          title: "S1",
          status: "idle",
          target: { kind: "local", working_dir: "/w" },
          created_at_ms: 1,
          updated_at_ms: 1,
        },
      ],
    }),
    "attention.list": () => ({ items: [] }),
    "pty.list": () => ({ ptys: [] }),
    "session.events": () => ({
      events: [
        persisted(1, { kind: "user_message", turn_id: "t1", content: "手順は？" }),
        persisted(2, { kind: "turn_started", turn_id: "t1" }),
        persisted(3, { kind: "text_delta", turn_id: "t1", delta: MESSAGE }),
        persisted(4, { kind: "turn_finished", turn_id: "t1", stop_reason: "completed" }),
      ],
      has_more: false,
    }),
    "glossary.settings.get": () => settings,
    "glossary.list": () => ({ entries }),
    "glossary.explain": explain,
    "glossary.upsert": upsert,
  };
  const rpc = (async (method: string, params?: never) => handlers[method]?.(params as never)) as RpcCaller;
  const store = new CoreStore(rpc);
  store.onEnvelope({ seq_id: 1, timestamp_ms: 1, event: { type: "connected", server_version: "1.2", current_seq_id: 4 } });
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  const connection = { callRpc: rpc } as unknown as DaemonConnection;
  const view = render(
    <CoreProvider value={{ store, connection }}>
      <AgentSessionPanel sessionId="s1" onTitle={() => {}} />
    </CoreProvider>,
  );
  await waitFor(() => expect(view.container.querySelectorAll(".nx-glossary-term").length).toBeGreaterThanOrEqual(2));
  const term = (text: string) =>
    [...view.container.querySelectorAll<HTMLElement>(".nx-glossary-term")].find((el) => el.textContent === text)!;
  return { view, connection, term, explain, upsert };
}

const sleep = (ms: number) => act(() => new Promise<void>((resolve) => setTimeout(resolve, ms)));

function assertNoInjectedMarkup() {
  expect(document.body.querySelector("script, img")).toBeNull();
  const handlers = [...document.body.querySelectorAll("*")].flatMap((el) =>
    el.getAttributeNames().filter((name) => name.startsWith("on")),
  );
  expect(handlers).toEqual([]);
}

describe("GlossaryPopover", () => {
  beforeEach(() => {
    vi.stubGlobal("innerWidth", 1024);
    vi.stubGlobal("innerHeight", 800);
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("本文の略語を軽量スパンで注釈し、本文・辞書に含まれるタグを DOM として生成しない", async () => {
    const { view, term } = await renderPanel();
    const body = view.container.querySelector('[data-role="assistant"] .message-body')!;
    expect(body.textContent).toBe(MESSAGE);
    const drp = term("DRP");
    expect(drp.getAttribute("data-glossary-source")).toBe("workspace_custom");
    expect(drp.getAttribute("data-glossary-offset")).toBe("0");
    expect(drp.getAttribute("role")).toBe("button");
    expect(drp.getAttribute("tabindex")).toBe("0");
    expect(drp.getAttribute("aria-haspopup")).toBe("dialog");
    await waitFor(() => expect(term("CI").getAttribute("data-glossary-source")).toBe("builtin"));

    fireEvent.click(term("DRP"));
    const dialog = await screen.findByRole("dialog", { name: "用語「DRP」の解説" });
    expect(dialog.hasAttribute("data-glossary-popover-root")).toBe(true);
    expect(dialog.textContent).toContain(`災害復旧計画 ${XSS_SCRIPT}`);
    expect(dialog.textContent).toContain(`本番 DB の復旧手順 ${XSS_IMG}`);
    assertNoInjectedMarkup();
  });

  it("描画・ホバー・フォーカスだけでは調査せず、明示クリックで前後抜粋を付けて 1 回だけ調査する", async () => {
    const { term, explain } = await renderPanel();
    fireEvent.pointerOver(term("CI"));
    await screen.findByRole("dialog", { name: "用語「CI」の解説" });
    fireEvent.pointerOut(term("CI"));
    fireEvent.focus(term("DRP"));
    await screen.findByRole("dialog", { name: "用語「DRP」の解説" });
    fireEvent.focus(term("CI"));
    await screen.findByRole("dialog", { name: "用語「CI」の解説" });
    await sleep(200);
    expect(explain).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "専用エージェントで詳しく調べる" }));
    await screen.findByText(/入力 120 \/ 出力 40 tok/);
    expect(explain).toHaveBeenCalledTimes(1);
    const params = (explain.mock.calls[0] as unknown[])[0] as { context_excerpt: string; workspace_id: string; force_refresh: boolean };
    expect(params).toMatchObject({ workspace_id: "w1", term: "CI", language: "ja", force_refresh: false });
    expect(params.context_excerpt).toContain("CI も通す");
    expect(params.context_excerpt.length).toBeLessThanOrEqual(SETTINGS.max_context_chars);
    const dialog = screen.getByRole("dialog");
    expect(dialog.textContent).toContain(`Continuous Integration ${XSS_SCRIPT}`);
    expect(screen.getByRole("button", { name: "専用エージェントで再調査" })).toBeTruthy();
    assertNoInjectedMarkup();
    expect(explain).toHaveBeenCalledTimes(1);
  });

  it("専用エージェント未設定なら調査せず、設定タブを開く要求だけを出す", async () => {
    const { term, explain, connection } = await renderPanel({ ...SETTINGS, agent_enabled: false });
    fireEvent.click(term("CI"));
    fireEvent.click(await screen.findByRole("button", { name: "専用エージェントを設定…" }));
    expect(glossaryStoreFor(connection).getState().modal).toEqual({ tab: "settings" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(explain).not.toHaveBeenCalled();
  });

  it("ホバーは離脱猶予内にポップオーバーへ移れば閉じず、ピン留め後は離脱しても閉じずに Escape で閉じる", async () => {
    const { term } = await renderPanel();
    fireEvent.pointerOver(term("DRP"));
    const dialog = await screen.findByRole("dialog");
    fireEvent.pointerOut(term("DRP"));
    fireEvent.pointerEnter(dialog);
    await sleep(250);
    expect(screen.getByRole("dialog")).toBeTruthy();
    fireEvent.pointerLeave(dialog);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    fireEvent.keyDown(term("DRP"), { key: "Enter" });
    expect((await screen.findByRole("dialog")).getAttribute("data-pinned")).toBe("true");
    fireEvent.pointerOut(term("DRP"));
    await sleep(250);
    expect(screen.getByRole("dialog")).toBeTruthy();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();

    fireEvent.click(term("DRP"));
    await screen.findByRole("dialog");
    fireEvent.pointerDown(document.body);
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("下側の余白が足りなければ上側へ反転し、左右は 12px 内側に収め、モバイル幅では幅いっぱいに広げる", async () => {
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.hasAttribute("data-glossary-popover-root")) return { width: 300, height: 200 } as DOMRect;
      return { top: 760, bottom: 780, left: 1000, right: 1030 } as DOMRect;
    });
    const { term } = await renderPanel();
    fireEvent.click(term("DRP"));
    const dialog = await screen.findByRole("dialog");
    expect(dialog.getAttribute("data-placement")).toBe("top");
    expect(dialog.style.top).toBe("552px");
    expect(dialog.style.left).toBe("712px");
    expect(dialog.hasAttribute("data-mobile")).toBe(false);

    vi.stubGlobal("innerWidth", 500);
    act(() => window.dispatchEvent(new Event("resize")));
    expect(dialog.style.left).toBe("12px");
    expect(dialog.style.width).toBe("476px");
    expect(dialog.hasAttribute("data-mobile")).toBe(true);
  });

  it("インラインフォームで 0 トークンのままワークスペース辞書へ保存する", async () => {
    const { term, upsert, explain } = await renderPanel();
    fireEvent.click(term("CI"));
    fireEvent.click(await screen.findByRole("button", { name: "辞書に保存 / 編集" }));
    expect(screen.getByRole("dialog").getAttribute("data-pinned")).toBe("true");
    fireEvent.change(screen.getByLabelText("簡潔な解説"), { target: { value: "社内の CI パイプライン" } });
    fireEvent.click(screen.getByRole("button", { name: "辞書に保存" }));
    await waitFor(() => expect(upsert).toHaveBeenCalledTimes(1));
    expect(upsert.mock.calls[0][0]).toMatchObject({
      scope: "workspace",
      workspace_id: "w1",
      term: "CI",
      summary: "社内の CI パイプライン",
      source: "manual",
    });
    await waitFor(() => expect(screen.queryByLabelText("簡潔な解説")).toBeNull());
    expect(explain).not.toHaveBeenCalled();
  });

  it("用語 A の調査中・失敗後に用語 B へ切り替えても、調査状態・結果・エラーを B へ持ち越さない", async () => {
    let rejectFirst!: (err: Error) => void;
    let resolveSecond!: (value: GlossaryExplainResult) => void;
    const explain = vi
      .fn<ExplainMock>()
      .mockImplementationOnce(() => new Promise((_, reject) => (rejectFirst = reject)))
      .mockImplementationOnce(() => new Promise((resolve) => (resolveSecond = resolve)));
    const { term } = await renderPanel(SETTINGS, { explain });
    const explainButton = () => screen.getByRole("button", { name: "専用エージェントで詳しく調べる" }) as HTMLButtonElement;

    fireEvent.click(term("CI"));
    await screen.findByRole("dialog", { name: "用語「CI」の解説" });
    fireEvent.click(explainButton());
    expect(await screen.findByRole("status")).toBeTruthy();
    expect(explainButton().disabled).toBe(true);

    fireEvent.click(term("DRP"));
    await screen.findByRole("dialog", { name: "用語「DRP」の解説" });
    expect(screen.queryByRole("status")).toBeNull();
    expect(explainButton().disabled).toBe(false);
    await act(async () => rejectFirst(new Error("用語 A の調査に失敗")));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByRole("dialog").textContent).not.toContain("用語 A の調査に失敗");

    fireEvent.click(term("CI"));
    await screen.findByRole("dialog", { name: "用語「CI」の解説" });
    expect(screen.queryByRole("alert")).toBeNull();
    fireEvent.click(explainButton());
    expect(await screen.findByRole("status")).toBeTruthy();
    fireEvent.click(term("DRP"));
    await screen.findByRole("dialog", { name: "用語「DRP」の解説" });
    await act(async () => resolveSecond(EXPLAINED));
    const dialog = screen.getByRole("dialog");
    expect(dialog.textContent).not.toContain("Continuous Integration");
    expect(dialog.textContent).toContain("災害復旧計画");
    expect(screen.queryByText(/入力 120 \/ 出力 40 tok/)).toBeNull();
    expect(screen.queryByRole("button", { name: "ワークスペース辞書に保存" })).toBeNull();
    expect(explain).toHaveBeenCalledTimes(2);
  });

  it("既存の手動定義へ調査結果を保存しても AI キャッシュへ格下げせず、別表記・追加の意味を保持する", async () => {
    const manual: GlossaryEntryRecord = {
      ...DRP_ENTRY,
      aliases: ["branch"],
      extra_senses: [{ expansion: "Data Recovery Point", summary: "データ復旧時点", category: "db_storage" }],
    };
    const explain = vi.fn<ExplainMock>(async () => ({
      ...EXPLAINED,
      term: "DRP",
      term_key: "DRP",
      summary: "災害時に業務を再開する計画",
      category: "testing",
      saved_entry: undefined,
    }));
    const { term, upsert } = await renderPanel(SETTINGS, { entries: [manual], explain });
    fireEvent.click(term("DRP"));
    fireEvent.click(await screen.findByRole("button", { name: "専用エージェントで詳しく調べる" }));
    fireEvent.click(await screen.findByRole("button", { name: "ワークスペース辞書に保存" }));
    await waitFor(() => expect(upsert).toHaveBeenCalledTimes(1));
    expect(upsert.mock.calls[0][0]).toMatchObject({
      scope: "workspace",
      workspace_id: "w1",
      term: "DRP",
      summary: "災害時に業務を再開する計画",
      aliases: ["branch"],
      extra_senses: manual.extra_senses,
      category: "architecture",
      source: "manual",
    });
    await screen.findByText("ワークスペース辞書へキャッシュ保存済み（次回から 0 トークン）");

    fireEvent.click(screen.getByRole("button", { name: "辞書に保存 / 編集" }));
    expect((screen.getByLabelText("別表記（カンマ区切り・任意）") as HTMLInputElement).value).toBe("branch");
    fireEvent.click(screen.getByRole("button", { name: "辞書に保存" }));
    await waitFor(() => expect(upsert).toHaveBeenCalledTimes(2));
    expect(upsert.mock.calls[1][0]).toMatchObject({
      aliases: ["branch"],
      extra_senses: manual.extra_senses,
      summary: "災害時に業務を再開する計画",
      source: "manual",
    });
  });

  it("低ビューポート高（480px）でも visualViewport 内に厳密クランプされ保存ボタンが見切れない", async () => {
    vi.stubGlobal("innerWidth", 1024);
    vi.stubGlobal("innerHeight", 480);
    vi.stubGlobal("visualViewport", {
      width: 1024,
      height: 480,
      offsetTop: 0,
      offsetLeft: 0,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    });
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.hasAttribute("data-glossary-popover-root")) return { width: 360, height: 500 } as DOMRect;
      return { top: 230, bottom: 250, left: 100, right: 160 } as DOMRect;
    });
    const { term } = await renderPanel();
    fireEvent.click(term("CI"));
    fireEvent.click(await screen.findByRole("button", { name: "辞書に保存 / 編集" }));
    const dialog = screen.getByRole("dialog");
    const top = Number.parseFloat(dialog.style.top);
    const maxHeight = Number.parseFloat(dialog.style.maxHeight);
    expect(top).toBeGreaterThanOrEqual(0);
    expect(maxHeight).toBeGreaterThan(0);
    expect(top + maxHeight).toBeLessThanOrEqual(480);
    const saveButton = screen.getByRole("button", { name: "辞書に保存" });
    expect(saveButton).toBeTruthy();
    expect(saveButton.closest(".nx-glossary-form-actions")).toBeTruthy();
  });

  it("editing=false の低高さから editing=true 展開時に自然高を再計測し下端が見切れない", async () => {
    vi.stubGlobal("innerWidth", 1024);
    vi.stubGlobal("innerHeight", 480);
    vi.stubGlobal("visualViewport", {
      width: 1024,
      height: 480,
      offsetTop: 0,
      offsetLeft: 0,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    });
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.hasAttribute("data-glossary-popover-root")) {
        const isEditing = Boolean(this.querySelector(".nx-glossary-form"));
        return { width: 360, height: isEditing ? 160 : 120 } as DOMRect;
      }
      return { top: 300, bottom: 320, left: 100, right: 160 } as DOMRect;
    });
    const scrollHeightSpy = vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.classList.contains("nx-glossary-popover-body")) {
        return this.querySelector(".nx-glossary-form") ? 440 : 80;
      }
      return 0;
    });
    const clientHeightSpy = vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.classList.contains("nx-glossary-popover-body")) {
        return this.querySelector(".nx-glossary-form") ? 120 : 80;
      }
      return 0;
    });
    const { term } = await renderPanel();
    fireEvent.click(term("CI"));
    const dialog = await screen.findByRole("dialog");
    expect(dialog.getAttribute("data-placement")).toBe("bottom");
    const initialTop = Number.parseFloat(dialog.style.top);
    const initialMaxHeight = Number.parseFloat(dialog.style.maxHeight);
    expect(initialTop).toBeGreaterThanOrEqual(12);
    expect(initialTop + initialMaxHeight).toBeLessThanOrEqual(480 - 12);

    fireEvent.click(screen.getByRole("button", { name: "辞書に保存 / 編集" }));
    // 自然高 = 160 + (440 - 120) = 480 -> 上側の方が余白が広いため上側へ反転し厳密クランプされる
    await waitFor(() => expect(dialog.getAttribute("data-placement")).toBe("top"));
    const expandedTop = Number.parseFloat(dialog.style.top);
    const expandedMaxHeight = Number.parseFloat(dialog.style.maxHeight);
    expect(expandedTop).toBeGreaterThanOrEqual(12);
    expect(expandedMaxHeight).toBeGreaterThan(0);
    expect(expandedTop + expandedMaxHeight).toBeLessThanOrEqual(480 - 12);
    scrollHeightSpy.mockRestore();
    clientHeightSpy.mockRestore();
  });

  it("360px 極小ビューポート（ピンチズーム offset 含む）でも上下左右が見切れない", async () => {
    vi.stubGlobal("innerWidth", 360);
    vi.stubGlobal("innerHeight", 360);
    vi.stubGlobal("visualViewport", {
      width: 360,
      height: 360,
      offsetTop: 20,
      offsetLeft: 40,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    });
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.hasAttribute("data-glossary-popover-root")) return { width: 360, height: 420 } as DOMRect;
      return { top: 190, bottom: 210, left: 60, right: 120 } as DOMRect;
    });
    const { term } = await renderPanel();
    fireEvent.click(term("CI"));
    const dialog = await screen.findByRole("dialog");
    const top = Number.parseFloat(dialog.style.top);
    const maxHeight = Number.parseFloat(dialog.style.maxHeight);
    expect(top).toBeGreaterThanOrEqual(20 + 12);
    expect(top + maxHeight).toBeLessThanOrEqual(20 + 360 - 12);
    expect(dialog.style.left).toBe("52px");
    expect(dialog.style.width).toBe("336px");
    expect(dialog.hasAttribute("data-mobile")).toBe(true);
  });

  it("visualViewport 未定義環境でも window.innerWidth / innerHeight へフォールバックして不変条件を満たす", async () => {
    vi.stubGlobal("innerWidth", 800);
    vi.stubGlobal("innerHeight", 360);
    vi.stubGlobal("visualViewport", undefined);
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.hasAttribute("data-glossary-popover-root")) return { width: 320, height: 400 } as DOMRect;
      return { top: 310, bottom: 330, left: 600, right: 640 } as DOMRect;
    });
    const { term } = await renderPanel();
    fireEvent.click(term("CI"));
    const dialog = await screen.findByRole("dialog");
    const top = Number.parseFloat(dialog.style.top);
    const maxHeight = Number.parseFloat(dialog.style.maxHeight);
    expect(top).toBeGreaterThanOrEqual(12);
    expect(maxHeight).toBeGreaterThan(0);
    expect(top + maxHeight).toBeLessThanOrEqual(360 - 12);
    expect(Number.parseFloat(dialog.style.left)).toBeLessThanOrEqual(800 - 12 - 320);
  });

  it("session_agent_cache の用語では再調査ボタンと force_refresh=true を使う", async () => {
    const sessionCacheEntry: GlossaryEntryRecord = {
      ...DRP_ENTRY,
      entry_id: "s-cache",
      scope: "session",
      workspace_id: undefined,
      session_id: "s1",
      source: "agent_cache",
    };
    const explain = vi.fn<ExplainMock>(async () => ({ ...EXPLAINED, term: "DRP", term_key: "DRP" }));
    const { term } = await renderPanel(SETTINGS, { entries: [sessionCacheEntry], explain });
    fireEvent.click(term("DRP"));
    const reExplainBtn = await screen.findByRole("button", { name: "専用エージェントで再調査" });
    fireEvent.click(reExplainBtn);
    await waitFor(() => expect(explain).toHaveBeenCalledTimes(1));
    expect((explain.mock.calls[0] as unknown[])[0]).toMatchObject({ term: "DRP", force_refresh: true });
  });
});
