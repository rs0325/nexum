import type { GlossaryEntryRecord } from "@nexum/rpc-types";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CoreProvider, CoreStore } from "../core-store";
import type { DaemonConnection, RpcCaller } from "../daemon-client";
import "../i18n";
import i18n from "../i18n";
import {
  GlossarySelectionToolbar,
  MAX_REGISTRABLE_SELECTION_LENGTH,
  buildSelectionContextMenuActions,
  extractRegistrableSelection,
  normalizeRegistrableTerm,
  placeSelectionToolbar,
} from "./GlossarySelectionToolbar";

function makeRect(init: { left: number; top: number; width: number; height: number }): DOMRect {
  return {
    x: init.left,
    y: init.top,
    left: init.left,
    top: init.top,
    width: init.width,
    height: init.height,
    right: init.left + init.width,
    bottom: init.top + init.height,
    toJSON: () => ({}),
  } as DOMRect;
}

function mockWindowSelection(params: {
  text: string;
  startContainer: Node;
  endContainer?: Node;
  rect?: DOMRect;
  isCollapsed?: boolean;
}) {
  const endContainer = params.endContainer ?? params.startContainer;
  const rect = params.rect ?? makeRect({ left: 120, top: 200, width: 80, height: 18 });
  const range = {
    startContainer: params.startContainer,
    endContainer,
    commonAncestorContainer: params.startContainer,
    getBoundingClientRect: () => rect,
    getClientRects: () => [rect],
  } as unknown as Range;
  const selection = {
    isCollapsed: params.isCollapsed ?? false,
    rangeCount: params.isCollapsed ? 0 : 1,
    getRangeAt: () => range,
    toString: () => params.text,
  } as unknown as Selection;
  return vi.spyOn(window, "getSelection").mockReturnValue(selection);
}

function createMockCoreContext(upsertMock: (params: Record<string, unknown>) => Promise<{ entry: GlossaryEntryRecord }>) {
  const rpc = (async (method: string, params?: Record<string, unknown>) => {
    if (method === "glossary.upsert") return upsertMock(params ?? {});
    if (method === "glossary.list") return { entries: [] };
    if (method === "glossary.settings.get") {
      return {
        annotations_enabled: true,
        highlight_unknown_acronyms: true,
        auto_extract_conversation: true,
        agent_enabled: false,
        auto_cache: false,
        max_context_chars: 160,
        timeout_secs: 25,
        updated_at_ms: 1,
      };
    }
    return {};
  }) as RpcCaller;
  const store = new CoreStore(rpc);
  const connection = { callRpc: rpc } as unknown as DaemonConnection;
  return { store, connection };
}

function Harness({
  onRegisterRequest,
  onSaved,
  workspaceId = "w1",
  projectId = "p1",
  sessionId = "s1",
}: {
  onRegisterRequest?: (term: string, contextExcerpt: string) => void;
  onSaved?: (entry: GlossaryEntryRecord) => void;
  workspaceId?: string | null;
  projectId?: string | null;
  sessionId?: string | null;
}) {
  const containerRef = useRef<HTMLDivElement>(null);
  return (
    <div>
      <div ref={containerRef} className="timeline">
        <div className="message-body" data-testid="message-body">
          Markdown で設計書を記述し、Mermaid で図を描画します。
        </div>
        <input data-testid="inner-input" defaultValue="editable text" />
      </div>
      <div data-testid="outside-body">外部のテキスト</div>
      <GlossarySelectionToolbar
        containerRef={containerRef}
        workspaceId={workspaceId}
        projectId={projectId}
        sessionId={sessionId}
        onRegisterRequest={onRegisterRequest}
        onSaved={onSaved}
      />
    </div>
  );
}

afterEach(() => {
  vi.restoreAllMocks();
  cleanup();
});

describe("normalizeRegistrableTerm / extractRegistrableSelection", () => {
  it("1〜80 文字の有効な選択文字列を正規化し、空白のみ・改行・超過を除外する", () => {
    expect(normalizeRegistrableTerm("  Markdown  ")).toBe("Markdown");
    expect(normalizeRegistrableTerm("a")).toBe("a");
    expect(normalizeRegistrableTerm("a".repeat(MAX_REGISTRABLE_SELECTION_LENGTH))).toBe(
      "a".repeat(MAX_REGISTRABLE_SELECTION_LENGTH),
    );
    expect(normalizeRegistrableTerm("")).toBeNull();
    expect(normalizeRegistrableTerm("   \t  ")).toBeNull();
    expect(normalizeRegistrableTerm("foo\nbar")).toBeNull();
    expect(normalizeRegistrableTerm("foo\rbar")).toBeNull();
    expect(normalizeRegistrableTerm("a".repeat(MAX_REGISTRABLE_SELECTION_LENGTH + 1))).toBeNull();
  });

  it("コンテナ外の選択や入力欄内の選択を除外する", () => {
    render(<Harness />);
    const messageEl = screen.getByTestId("message-body");
    const outsideEl = screen.getByTestId("outside-body");
    const inputEl = screen.getByTestId("inner-input");
    const container = messageEl.parentElement!;

    mockWindowSelection({ text: "Markdown", startContainer: outsideEl.firstChild! });
    expect(extractRegistrableSelection(window.getSelection(), { container })).toBeNull();

    mockWindowSelection({ text: "editable", startContainer: inputEl });
    expect(extractRegistrableSelection(window.getSelection(), { container })).toBeNull();

    mockWindowSelection({ text: "Markdown", startContainer: messageEl.firstChild! });
    const extracted = extractRegistrableSelection(window.getSelection(), { container });
    expect(extracted?.term).toBe("Markdown");
    expect(extracted?.contextExcerpt).toContain("Markdown");
  });

  it("右クリックメニュー向けヘルパーがコピーと辞書登録アクションを返す", () => {
    render(<Harness />);
    const messageEl = screen.getByTestId("message-body");
    const container = messageEl.parentElement!;
    mockWindowSelection({ text: "Mermaid", startContainer: messageEl.firstChild! });

    const actions = buildSelectionContextMenuActions(window.getSelection(), i18n.t.bind(i18n), { container });
    expect(actions.map((a) => a.id)).toEqual(["copy", "register_glossary"]);
    expect(actions[1]?.term).toBe("Mermaid");
    expect(actions[1]?.label).toContain("Mermaid");

    mockWindowSelection({ text: "   ", startContainer: messageEl.firstChild! });
    expect(buildSelectionContextMenuActions(window.getSelection(), i18n.t.bind(i18n), { container })).toEqual([]);
  });
});

describe("placeSelectionToolbar", () => {
  it("通常は選択範囲の直上に中央揃えで配置する", () => {
    const pos = placeSelectionToolbar(
      makeRect({ left: 300, top: 200, width: 100, height: 20 }),
      { width: 200, height: 34 },
      { width: 1200, height: 800, offsetTop: 0, offsetLeft: 0 },
    );
    expect(pos.placement).toBe("top");
    expect(pos.top).toBe(200 - 8 - 34);
    expect(pos.left).toBe(250);
  });

  it("上端に余裕がない場合は直下へ折り返し、左右もビューポート内にクランプする", () => {
    const pos = placeSelectionToolbar(
      makeRect({ left: 4, top: 10, width: 40, height: 18 }),
      { width: 240, height: 34 },
      { width: 320, height: 600, offsetTop: 0, offsetLeft: 0 },
    );
    expect(pos.placement).toBe("bottom");
    expect(pos.top).toBe(10 + 18 + 8);
    expect(pos.left).toBe(12);

    const rightClamped = placeSelectionToolbar(
      makeRect({ left: 310, top: 200, width: 40, height: 18 }),
      { width: 200, height: 34 },
      { width: 320, height: 600, offsetTop: 0, offsetLeft: 0 },
    );
    expect(rightClamped.left).toBe(320 - 12 - 200);
  });
});

describe("GlossarySelectionToolbar", () => {
  it("コンテナ内でテキスト選択するとフローティングピルを表示し、クリックで登録コールバックを発火する", () => {
    const onRegisterRequest = vi.fn();
    render(<Harness onRegisterRequest={onRegisterRequest} />);
    const messageEl = screen.getByTestId("message-body");

    mockWindowSelection({ text: "Markdown", startContainer: messageEl.firstChild! });
    act(() => {
      fireEvent.mouseUp(document);
    });

    const toolbar = document.querySelector("[data-glossary-selection-toolbar]");
    expect(toolbar).not.toBeNull();
    const button = screen.getByRole("button", { name: /Markdown/ });
    fireEvent.click(button);

    expect(onRegisterRequest).toHaveBeenCalledTimes(1);
    expect(onRegisterRequest.mock.calls[0]?.[0]).toBe("Markdown");
    expect(onRegisterRequest.mock.calls[0]?.[1]).toContain("Markdown");
    expect(document.querySelector("[data-glossary-selection-toolbar]")).toBeNull();
  });

  it("空白のみの選択や折りたたみ選択ではピルを表示しない", () => {
    render(<Harness />);
    const messageEl = screen.getByTestId("message-body");

    mockWindowSelection({ text: "   ", startContainer: messageEl.firstChild! });
    act(() => {
      fireEvent.mouseUp(document);
    });
    expect(document.querySelector("[data-glossary-selection-toolbar]")).toBeNull();

    mockWindowSelection({ text: "Markdown", startContainer: messageEl.firstChild!, isCollapsed: true });
    act(() => {
      fireEvent.mouseUp(document);
    });
    expect(document.querySelector("[data-glossary-selection-toolbar]")).toBeNull();
  });

  it("外部コールバック未指定時は 4 スコープ登録フォームを開き、選択語を初期値 term にして保存できる", async () => {
    const savedEntry: GlossaryEntryRecord = {
      entry_id: "e-sel-1",
      scope: "session",
      session_id: "s1",
      term: "Mermaid",
      term_key: "MERMAID",
      aliases: [],
      summary: "テキストから図を描画する記法",
      category: "custom",
      extra_senses: [],
      source: "manual",
      created_at_ms: 1,
      updated_at_ms: 1,
    };
    const upsertMock = vi.fn(async (_params: Record<string, unknown>) => ({ entry: savedEntry }));
    const onSaved = vi.fn();
    const coreValue = createMockCoreContext(upsertMock);

    render(
      <CoreProvider value={coreValue}>
        <Harness onSaved={onSaved} />
      </CoreProvider>,
    );
    const messageEl = screen.getByTestId("message-body");
    mockWindowSelection({ text: "Mermaid", startContainer: messageEl.firstChild! });
    act(() => {
      fireEvent.mouseUp(document);
    });

    fireEvent.click(screen.getByRole("button", { name: /Mermaid/ }));

    const dialog = screen.getByRole("dialog");
    expect(dialog).toBeTruthy();

    // 4 スコープ（session / workspace / project / global）すべてが選択可能である。
    const selects = dialog.querySelectorAll("select");
    const scopeSelect = selects[1] as HTMLSelectElement;
    expect(Array.from(scopeSelect.options).map((o) => o.value)).toEqual(["session", "workspace", "project", "global"]);
    expect(Array.from(scopeSelect.options).every((o) => !o.disabled)).toBe(true);

    // 初期値 term に選択文字列が入っている。
    const termInput = dialog.querySelector("input.mono") as HTMLInputElement;
    expect(termInput.value).toBe("Mermaid");

    // スコープを session に変更し、解説を入力して保存する。
    fireEvent.change(scopeSelect, { target: { value: "session" } });
    const summaryInput = dialog.querySelectorAll("textarea")[0] as HTMLTextAreaElement;
    fireEvent.change(summaryInput, { target: { value: "テキストから図を描画する記法" } });
    fireEvent.submit(dialog.querySelector("form")!);

    await waitFor(() => {
      expect(upsertMock).toHaveBeenCalledTimes(1);
    });
    expect(upsertMock).toHaveBeenCalledWith(
      expect.objectContaining({
        scope: "session",
        session_id: "s1",
        term: "Mermaid",
        summary: "テキストから図を描画する記法",
      }),
    );
    expect(onSaved).toHaveBeenCalledWith(savedEntry);
    expect(document.querySelector("[data-glossary-selection-popover]")).toBeNull();
  });
});
