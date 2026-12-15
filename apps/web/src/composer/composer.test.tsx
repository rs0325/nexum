import { createRef, useState } from "react";
import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import "../i18n";
import {
  AttachmentBar,
  formatByteSize,
  isPathWithinAllowedRoots,
  useComposerDropAndPaste,
  useDesktopComposerFileDrop,
  type ComposerAttachmentItem,
  type DesktopComposerFileDropOptions,
} from "./AttachmentBar";
import { ComposerMarkdownEditor, splitEditableMarkdownBlocks } from "./ComposerMarkdownEditor";
import type { ComposerInputMode } from "./promptSettingsStore";
import { ModelPickerPopover, type ModelPickerOption } from "./ModelPickerPopover";
import {
  applyAutocompleteSelection,
  detectAutocompleteTrigger,
  PromptAutocompletePopover,
  type PromptAutocompleteHandle,
} from "./PromptAutocompletePopover";
import { PromptQueueBar, type QueuedPromptItem } from "./PromptQueueBar";
import {
  resolveSpeechLanguage,
  useVoiceInput,
  type SpeechRecognitionLike,
} from "./useVoiceInput";

class FakeSpeechRecognition implements SpeechRecognitionLike {
  static latest: FakeSpeechRecognition | null = null;
  lang = "";
  continuous = false;
  interimResults = false;
  onstart: (() => void) | null = null;
  onresult: ((event: { resultIndex: number; results: { length: number; [i: number]: { isFinal: boolean; length: number; [j: number]: { transcript: string } } } }) => void) | null = null;
  onerror: ((event: { error: string; message?: string }) => void) | null = null;
  onend: (() => void) | null = null;
  started = false;
  stopped = false;
  aborted = false;

  constructor() {
    FakeSpeechRecognition.latest = this;
  }

  start(): void {
    this.started = true;
    this.onstart?.();
  }

  stop(): void {
    this.stopped = true;
    this.onend?.();
  }

  abort(): void {
    this.aborted = true;
  }
}

beforeEach(() => {
  FakeSpeechRecognition.latest = null;
  delete window.SpeechRecognition;
  delete window.webkitSpeechRecognition;
});

afterEach(() => {
  cleanup();
  delete window.SpeechRecognition;
  delete window.webkitSpeechRecognition;
  vi.restoreAllMocks();
});

describe("useVoiceInput", () => {
  it("未対応環境では supported=false を返し安全に非活性化する", () => {
    const { result } = renderHook(() => useVoiceInput({ language: "ja" }));
    expect(result.current.supported).toBe(false);
    expect(result.current.listening).toBe(false);

    act(() => {
      result.current.toggle();
    });
    expect(result.current.listening).toBe(false);
  });

  it("Web Speech API 対応環境で言語連動・暫定/確定テキスト・録音終了・アンマウント時 abort が動作する", () => {
    expect(resolveSpeechLanguage("ja")).toBe("ja-JP");
    expect(resolveSpeechLanguage("en")).toBe("en-US");

    window.webkitSpeechRecognition = FakeSpeechRecognition;
    const onFinal = vi.fn();
    const onInterim = vi.fn();

    const { result, unmount } = renderHook(() =>
      useVoiceInput({
        language: "ja",
        onFinalTranscript: onFinal,
        onInterimTranscript: onInterim,
      }),
    );

    expect(result.current.supported).toBe(true);

    act(() => {
      result.current.start();
    });

    const instance = FakeSpeechRecognition.latest!;
    expect(instance).toBeTruthy();
    expect(instance.lang).toBe("ja-JP");
    expect(result.current.listening).toBe(true);

    act(() => {
      instance.onresult?.({
        resultIndex: 0,
        results: {
          length: 1,
          0: { isFinal: false, length: 1, 0: { transcript: "こんにちは" } },
        },
      });
    });
    expect(result.current.interimTranscript).toBe("こんにちは");
    expect(onInterim).toHaveBeenCalledWith("こんにちは");

    act(() => {
      instance.onresult?.({
        resultIndex: 0,
        results: {
          length: 1,
          0: { isFinal: true, length: 1, 0: { transcript: "テスト送信" } },
        },
      });
    });
    expect(onFinal).toHaveBeenCalledWith("テスト送信");

    act(() => {
      result.current.stop();
    });
    expect(instance.stopped).toBe(true);
    expect(result.current.listening).toBe(false);

    // 再度開始してアンマウント時に abort が呼ばれること
    act(() => {
      result.current.start();
    });
    const secondInstance = FakeSpeechRecognition.latest!;
    unmount();
    expect(secondInstance.aborted).toBe(true);
  });

  it("多重 start() 時に旧インスタンスのハンドラを無効化し、遅延した旧 onend / onerror を無視する", () => {
    window.webkitSpeechRecognition = FakeSpeechRecognition;
    const { result } = renderHook(() => useVoiceInput({ language: "ja" }));

    act(() => {
      result.current.start();
    });
    const firstInstance = FakeSpeechRecognition.latest!;
    const savedOldOnEnd = firstInstance.onend;
    const savedOldOnError = firstInstance.onerror;

    act(() => {
      result.current.start();
    });
    const secondInstance = FakeSpeechRecognition.latest!;
    expect(firstInstance.aborted).toBe(true);
    expect(firstInstance.onend).toBeNull();
    expect(firstInstance.onerror).toBeNull();
    expect(secondInstance).not.toBe(firstInstance);
    expect(result.current.listening).toBe(true);

    // 仮に旧クロージャが非同期遅延で呼ばれても新インスタンスの listening / error を壊さないこと
    act(() => {
      savedOldOnError?.({ error: "network" });
      savedOldOnEnd?.();
    });
    expect(result.current.listening).toBe(true);
    expect(result.current.error).toBeNull();
  });
});

describe("AttachmentBar & useComposerDropAndPaste", () => {
  it("ファイル添付・フォルダ参照・チップ表示と個別削除が動作する", async () => {
    expect(formatByteSize(512)).toBe("512 B");
    expect(formatByteSize(2048)).toBe("2.0 KB");

    const onAddFiles = vi.fn();
    const onAddDirectory = vi.fn();
    const onRemove = vi.fn();
    const pickDirectory = vi.fn().mockResolvedValue({ canceled: false, path: "/workspace/src" });

    const attachments: ComposerAttachmentItem[] = [
      {
        id: "att-1",
        kind: "image",
        displayName: "shot.png",
        byteLength: 4096,
        previewUrl: "blob:preview-1",
      },
      {
        id: "att-2",
        kind: "directory",
        displayName: "src",
        hostPath: "/workspace/src",
      },
    ];

    const { container } = render(
      <AttachmentBar
        attachments={attachments}
        onAddFiles={onAddFiles}
        onAddDirectory={onAddDirectory}
        pickDirectory={pickDirectory}
        onRemove={onRemove}
      />,
    );

    const fileInput = container.querySelector<HTMLInputElement>("input[type='file']")!;
    const file = new File(["hello"], "note.txt", { type: "text/plain" });
    fireEvent.change(fileInput, { target: { files: [file] } });
    expect(onAddFiles).toHaveBeenCalledWith([file]);

    fireEvent.click(screen.getByRole("button", { name: "フォルダを添付" }));
    await waitFor(() => expect(onAddDirectory).toHaveBeenCalledWith("/workspace/src"));

    expect(container.querySelector("img.nx-attachment-thumb")?.getAttribute("src")).toBe("blob:preview-1");
    expect(screen.getByText("4.0 KB")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "shot.png を削除" }));
    expect(onRemove).toHaveBeenCalledWith("att-1");
  });

  it("クリップボード画像貼り付けとドラッグ＆ドロップを処理する", () => {
    const onAddFiles = vi.fn();

    function DropPasteHost() {
      const { dragActive, dropHandlers, onPaste } = useComposerDropAndPaste({ onAddFiles });
      return (
        <div data-testid="dropzone" data-drag={String(dragActive)} {...dropHandlers}>
          <textarea data-testid="editor" onPaste={onPaste} />
        </div>
      );
    }

    render(<DropPasteHost />);

    const imageFile = new File(["png"], "clip.png", { type: "image/png" });
    fireEvent.paste(screen.getByTestId("editor"), {
      clipboardData: {
        items: [{ kind: "file", type: "image/png", getAsFile: () => imageFile }],
        files: [imageFile],
      },
    });
    expect(onAddFiles).toHaveBeenCalledWith([imageFile]);

    const droppedFile = new File(["csv"], "data.csv", { type: "text/csv" });
    const dropzone = screen.getByTestId("dropzone");
    // テキストドラッグでは dragActive にならないこと
    fireEvent.dragEnter(dropzone, { dataTransfer: { types: ["text/plain"] } });
    expect(dropzone.getAttribute("data-drag")).toBe("false");

    fireEvent.dragEnter(dropzone, { dataTransfer: { types: ["Files"] } });
    expect(dropzone.getAttribute("data-drag")).toBe("true");
    fireEvent.drop(dropzone, { dataTransfer: { types: ["Files"], files: [droppedFile] } });
    expect(dropzone.getAttribute("data-drag")).toBe("false");
    expect(onAddFiles).toHaveBeenCalledWith([droppedFile]);
  });

  it("maxFileBytes 超過ファイルの拒否と onDirectoryError コールバックが動作する", async () => {
    const onAddFiles = vi.fn();
    const onFileSizeExceeded = vi.fn();
    const onDirectoryError = vi.fn();
    const pickDirectory = vi.fn().mockRejectedValue(new Error("permission denied"));

    const { container } = render(
      <AttachmentBar
        attachments={[]}
        onAddFiles={onAddFiles}
        onAddDirectory={vi.fn()}
        pickDirectory={pickDirectory}
        onDirectoryError={onDirectoryError}
        maxFileBytes={4}
        onFileSizeExceeded={onFileSizeExceeded}
        onRemove={vi.fn()}
      />,
    );

    const fileInput = container.querySelector<HTMLInputElement>("input[type='file']")!;
    const small = new File(["ok"], "ok.txt", { type: "text/plain" });
    const large = new File(["123456789"], "big.txt", { type: "text/plain" });
    fireEvent.change(fileInput, { target: { files: [small, large] } });
    expect(onAddFiles).toHaveBeenCalledWith([small]);
    expect(onFileSizeExceeded).toHaveBeenCalledWith([large], 4);

    fireEvent.click(screen.getByRole("button", { name: "フォルダを添付" }));
    await waitFor(() => expect(onDirectoryError).toHaveBeenCalledTimes(1));
  });
});

describe("ModelPickerPopover", () => {
  const sampleOptions: ModelPickerOption[] = [
    {
      id: "claude-sonnet-4-6",
      displayName: "Claude Sonnet 4.6",
      providerId: "anthropic",
      providerName: "Anthropic",
      favorite: true,
    },
    {
      id: "gpt-5.4",
      displayName: "GPT-5.4",
      providerId: "openai",
      providerName: "OpenAI",
    },
    {
      id: "gemini-2.5-pro",
      displayName: "Gemini 2.5 Pro",
      providerId: "google",
      providerName: "Google",
    },
  ];

  it("3 列モデルピッカーでプロバイダ切替・検索・選択・カスタムモデル・推論レベル選択ができる", () => {
    const onSelectModel = vi.fn();
    const onSelectReasoning = vi.fn();

    render(
      <ModelPickerPopover
        options={sampleOptions}
        selectedModelId="claude-sonnet-4-6"
        selectedReasoning="medium"
        onSelectModel={onSelectModel}
        onSelectReasoning={onSelectReasoning}
      />,
    );

    // トリガボタンからポップオーバーを開く
    fireEvent.click(screen.getByRole("button", { name: /Claude Sonnet 4\.6/ }));
    expect(screen.getByRole("dialog")).toBeTruthy();

    // プロバイダタブ (OpenAI) で絞り込み
    fireEvent.click(screen.getByRole("tab", { name: "OpenAI" }));
    expect(screen.getByRole("option", { name: /GPT-5\.4/ })).toBeTruthy();
    expect(screen.queryByRole("option", { name: /Gemini 2\.5 Pro/ })).toBeNull();

    // ALL に戻して検索
    fireEvent.click(screen.getByTitle("すべて"));
    fireEvent.change(screen.getByLabelText("モデルを検索"), { target: { value: "gemini" } });
    expect(screen.getByRole("option", { name: /Gemini 2\.5 Pro/ })).toBeTruthy();

    // 右列の推論レベルを選択
    fireEvent.click(screen.getByRole("radio", { name: /High/ }));
    expect(onSelectReasoning).toHaveBeenCalledWith("high");

    // モデル選択
    fireEvent.click(screen.getByRole("option", { name: /Gemini 2\.5 Pro/ }));
    expect(onSelectModel).toHaveBeenCalledWith("gemini-2.5-pro");
  });

  it("カスタムモデル ID の入力適用ができる", () => {
    const onSelectModel = vi.fn();
    render(
      <ModelPickerPopover
        options={sampleOptions}
        defaultOpen
        onSelectModel={onSelectModel}
      />,
    );

    fireEvent.change(screen.getByLabelText("カスタムモデル ID"), {
      target: { value: "ollama::qwen3-coder" },
    });
    fireEvent.click(screen.getByRole("button", { name: "適用" }));
    expect(onSelectModel).toHaveBeenCalledWith("ollama::qwen3-coder");
  });

  it("入力欄フォーカス時の Ctrl+1 誤爆を防ぎ、disabled 遷移で自動クローズする", () => {
    const onSelectModel = vi.fn();
    const { rerender } = render(
      <ModelPickerPopover
        options={sampleOptions}
        defaultOpen
        onSelectModel={onSelectModel}
      />,
    );

    const customInput = screen.getByLabelText("カスタムモデル ID");
    customInput.focus();
    fireEvent.keyDown(customInput, { key: "1", ctrlKey: true });
    expect(onSelectModel).not.toHaveBeenCalled();

    rerender(
      <ModelPickerPopover
        options={sampleOptions}
        defaultOpen
        disabled
        onSelectModel={onSelectModel}
      />,
    );
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});

describe("PromptAutocompletePopover", () => {
  it("@ / $ / 行頭 / のトリガ検出と差し込みを正しく行う", () => {
    const fileTrig = detectAutocompleteTrigger("確認して @src/ap", 12);
    expect(fileTrig).toEqual({ kind: "file", query: "src/ap", startIndex: 5, endIndex: 12 });
    expect(applyAutocompleteSelection("確認して @src/ap", fileTrig!, "@src/app.ts")).toEqual({
      nextText: "確認して @src/app.ts ",
      nextCursor: 17,
    });

    const skillTrig = detectAutocompleteTrigger("使って $rev", 8);
    expect(skillTrig).toEqual({ kind: "skill", query: "rev", startIndex: 4, endIndex: 8 });

    const cmdTrig = detectAutocompleteTrigger("/pl", 3);
    expect(cmdTrig).toEqual({ kind: "command", query: "pl", startIndex: 0, endIndex: 3 });

    // 行途中のスラッシュやパス表記・金額 `$100` は誤発火しない
    expect(detectAutocompleteTrigger("a/b", 3)).toBeNull();
    expect(detectAutocompleteTrigger("/usr/local/bin", 14)).toBeNull();
    expect(detectAutocompleteTrigger("価格は $100", 9)).toBeNull();
  });

  it("@ ファイル・$ スキル・/ コマンド補完とキーボード選択が動作する", async () => {
    const onSearchFiles = vi.fn().mockResolvedValue([
      { relative_path: "apps/web/src/App.tsx", is_dir: false },
      { relative_path: "apps/web/src/composer", is_dir: true },
    ]);
    const onListSkills = vi.fn().mockResolvedValue([
      { name: "review-pr", description: "PR レビュー支援", source: "workspace" },
    ]);
    const onInsertText = vi.fn();
    const onExecuteCommand = vi.fn();
    const ref = createRef<PromptAutocompleteHandle>();

    const { rerender } = render(
      <PromptAutocompletePopover
        ref={ref}
        text="見て @app"
        cursorPos={7}
        onSearchFiles={onSearchFiles}
        onListSkills={onListSkills}
        onInsertText={onInsertText}
        onExecuteCommand={onExecuteCommand}
      />,
    );

    await waitFor(() => {
      expect(screen.getByRole("option", { name: /apps\/web\/src\/App\.tsx/ })).toBeTruthy();
    });

    // ArrowDown で 2 件目へ移動し Enter で確定
    act(() => {
      ref.current?.handleKeyDown({ key: "ArrowDown", preventDefault: vi.fn() } as never);
    });
    act(() => {
      ref.current?.handleKeyDown({ key: "Enter", preventDefault: vi.fn() } as never);
    });
    expect(onInsertText).toHaveBeenCalledWith("見て @apps/web/src/composer ", 26);

    // $ スキル補完
    rerender(
      <PromptAutocompletePopover
        ref={ref}
        text="$rev"
        cursorPos={4}
        onSearchFiles={onSearchFiles}
        onListSkills={onListSkills}
        onInsertText={onInsertText}
        onExecuteCommand={onExecuteCommand}
      />,
    );
    await waitFor(() => {
      expect(screen.getByRole("option", { name: /\$review-pr/ })).toBeTruthy();
    });
    act(() => {
      ref.current?.handleKeyDown({ key: "Tab", preventDefault: vi.fn() } as never);
    });
    expect(onInsertText).toHaveBeenCalledWith("$review-pr ", 11);

    // / スラッシュコマンド補完
    rerender(
      <PromptAutocompletePopover
        ref={ref}
        text="/pl"
        cursorPos={3}
        onSearchFiles={onSearchFiles}
        onListSkills={onListSkills}
        onInsertText={onInsertText}
        onExecuteCommand={onExecuteCommand}
      />,
    );
    expect(screen.getByRole("option", { name: /\/plan/ })).toBeTruthy();
    act(() => {
      ref.current?.handleKeyDown({ key: "Enter", preventDefault: vi.fn() } as never);
    });
    expect(onExecuteCommand).toHaveBeenCalledWith("/plan");
  });

  it("クエリ切替時に旧候補を即時クリアし、IME 変換中 Enter を横取りしない", async () => {
    const deferred: {
      resolve?: (files: Array<{ relative_path: string; is_dir: boolean }>) => void;
    } = {};
    const onSearchFiles = vi
      .fn()
      .mockResolvedValueOnce([{ relative_path: "src/old.ts", is_dir: false }])
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            deferred.resolve = resolve;
          }),
      );
    const onInsertText = vi.fn();
    const ref = createRef<PromptAutocompleteHandle>();

    const { rerender } = render(
      <PromptAutocompletePopover
        ref={ref}
        text="@old"
        cursorPos={4}
        onSearchFiles={onSearchFiles}
        onInsertText={onInsertText}
      />,
    );

    await waitFor(() => {
      expect(screen.getByRole("option", { name: /src\/old\.ts/ })).toBeTruthy();
    });

    // IME 変換中 Enter は横取りせず false を返す
    const preventDefault = vi.fn();
    let handled = true;
    act(() => {
      handled =
        ref.current?.handleKeyDown({
          key: "Enter",
          keyCode: 229,
          nativeEvent: { isComposing: true },
          preventDefault,
        } as never) ?? true;
    });
    expect(handled).toBe(false);
    expect(preventDefault).not.toHaveBeenCalled();
    expect(onInsertText).not.toHaveBeenCalled();

    // クエリ変化直後は旧候補が即時クリアされ、検索中表示へ移る
    rerender(
      <PromptAutocompletePopover
        ref={ref}
        text="@new"
        cursorPos={4}
        onSearchFiles={onSearchFiles}
        onInsertText={onInsertText}
      />,
    );
    expect(screen.queryByRole("option", { name: /src\/old\.ts/ })).toBeNull();
    expect(screen.getByText("検索中…")).toBeTruthy();

    deferred.resolve?.([{ relative_path: "src/new.ts", is_dir: false }]);
    await waitFor(() => {
      expect(screen.getByRole("option", { name: /src\/new\.ts/ })).toBeTruthy();
    });
  });
});

describe("PromptQueueBar", () => {
  it("空のときは描画せず、待機項目で今すぐ反映・編集・取消・再開が動作する", () => {
    const onInterruptNow = vi.fn();
    const onEdit = vi.fn();
    const onCancel = vi.fn();
    const onResume = vi.fn();

    const { container, rerender } = render(
      <PromptQueueBar
        items={[]}
        onInterruptNow={onInterruptNow}
        onEdit={onEdit}
        onCancel={onCancel}
      />,
    );
    expect(container.firstChild).toBeNull();

    const items: QueuedPromptItem[] = [
      {
        id: "q-1",
        prompt: "テストを追加して",
        attachments: [{ id: "a-1", displayName: "spec.md", kind: "text_file" }],
        createdAtMs: 1000,
      },
      {
        id: "q-2",
        prompt: "ビルド確認して",
        createdAtMs: 2000,
      },
    ];

    rerender(
      <PromptQueueBar
        items={items}
        paused
        onInterruptNow={onInterruptNow}
        onEdit={onEdit}
        onCancel={onCancel}
        onResume={onResume}
      />,
    );

    expect(screen.getByText("待機キュー (2)")).toBeTruthy();
    const promptEl = screen.getByText("テストを追加して");
    expect(promptEl).toBeTruthy();
    expect(promptEl.getAttribute("title")).toBe("テストを追加して");

    fireEvent.click(screen.getByRole("button", { name: "再開して送信" }));
    expect(onResume).toHaveBeenCalledTimes(1);

    // busyItemId 指定時は「再開して送信」ボタンも disabled になること
    rerender(
      <PromptQueueBar
        items={items}
        paused
        busyItemId="q-1"
        onInterruptNow={onInterruptNow}
        onEdit={onEdit}
        onCancel={onCancel}
        onResume={onResume}
      />,
    );
    expect((screen.getByRole("button", { name: "再開して送信" }) as HTMLButtonElement).disabled).toBe(true);

    rerender(
      <PromptQueueBar
        items={items}
        paused
        onInterruptNow={onInterruptNow}
        onEdit={onEdit}
        onCancel={onCancel}
        onResume={onResume}
      />,
    );

    const interruptButtons = screen.getAllByRole("button", { name: "今すぐ反映" });
    fireEvent.click(interruptButtons[0]);
    expect(onInterruptNow).toHaveBeenCalledWith("q-1");

    const editButtons = screen.getAllByRole("button", { name: "編集" });
    fireEvent.click(editButtons[1]);
    expect(onEdit).toHaveBeenCalledWith("q-2");

    const cancelButtons = screen.getAllByRole("button", { name: "取消" });
    fireEvent.click(cancelButtons[0]);
    expect(onCancel).toHaveBeenCalledWith("q-1");
  });
});

describe("splitEditableMarkdownBlocks", () => {
  const roundTrip = (text: string) => splitEditableMarkdownBlocks(text).map((b) => b.raw).join("");

  it("見出し・段落・リスト・コード・引用を空行区切りで分割し、オフセットが連続する", () => {
    const text = "# Title\n\nPara line1\nline2\n\n- a\n- b\n\n```js\nconst a = 1;\n\nconst b = 2;\n```\n\n> quote\n";
    const blocks = splitEditableMarkdownBlocks(text);
    expect(blocks.map((b) => b.raw)).toEqual([
      "# Title\n\n",
      "Para line1\nline2\n\n",
      "- a\n- b\n\n",
      "```js\nconst a = 1;\n\nconst b = 2;\n```\n\n",
      "> quote\n",
    ]);
    let offset = 0;
    for (const block of blocks) {
      expect(block.startOffset).toBe(offset);
      expect(block.endOffset).toBe(offset + block.raw.length);
      expect(text.slice(block.startOffset, block.endOffset)).toBe(block.raw);
      offset = block.endOffset;
    }
    expect(new Set(blocks.map((b) => b.id)).size).toBe(blocks.length);
  });

  it("フェンス内の空行・短い閉じフェンス・未閉鎖フェンスでは分割しない", () => {
    expect(splitEditableMarkdownBlocks("~~~~\n```\n\nx\n~~~\n\ny\n~~~~\n\nafter").map((b) => b.raw)).toEqual([
      "~~~~\n```\n\nx\n~~~\n\ny\n~~~~\n\n",
      "after",
    ]);
    expect(splitEditableMarkdownBlocks("```\na\n\n\nb").map((b) => b.raw)).toEqual(["```\na\n\n\nb"]);
  });

  it("空文字・空白のみ・先頭空行・CRLF・末尾空白でもラウンドトリップが厳密に一致する", () => {
    expect(splitEditableMarkdownBlocks("")).toEqual([]);
    for (const text of ["", "   ", "\n\n\nabc", "a\r\n\r\nb\r\n", "a\n\n\n\n", "  \n\t\nx\n \ny  ", "x"]) {
      expect(roundTrip(text)).toBe(text);
    }
    expect(splitEditableMarkdownBlocks("\n\nabc")).toHaveLength(1);
  });
});

function EditorHost({ initial, mode = "markdown_live" }: { initial: string; mode?: ComposerInputMode }) {
  const [value, setValue] = useState(initial);
  const [current, setCurrent] = useState<ComposerInputMode>(mode);
  return (
    <div>
      <ComposerMarkdownEditor
        value={value}
        onChange={(next) => setValue(next)}
        mode={current}
        onModeChange={setCurrent}
        showModeToggle
        aria-label="prompt"
        placeholder="入力"
      />
      <pre data-testid="value">{value}</pre>
      <button type="button" data-testid="outside">
        outside
      </button>
    </div>
  );
}

const currentValue = () => screen.getByTestId("value").textContent;
const editorInput = () => screen.getByLabelText("prompt") as HTMLTextAreaElement;

describe("ComposerMarkdownEditor", () => {
  it("markdown_live ⇔ raw の切替で内容が欠損せず、確定ブロックを整形表示する", () => {
    const initial = "# Title\n\nbody  text\n\n\n";
    const { container } = render(<EditorHost initial={initial} />);

    expect(container.querySelectorAll(".nx-md-live-block")).toHaveLength(2);
    expect(container.querySelector("h1")?.textContent).toBe("Title");
    expect(screen.queryByLabelText("prompt")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Raw" }));
    expect(editorInput().value).toBe(initial);
    fireEvent.change(editorInput(), { target: { value: `${initial}tail`, selectionStart: initial.length + 4 } });
    expect(currentValue()).toBe(`${initial}tail`);

    fireEvent.click(screen.getByRole("button", { name: "Markdown" }));
    expect(currentValue()).toBe(`${initial}tail`);
    expect(container.querySelectorAll(".nx-md-live-block")).toHaveLength(3);
  });

  it("空の入力では textarea とプレースホルダを表示する", () => {
    render(<EditorHost initial="" />);
    expect(editorInput().placeholder).toBe("入力");
  });

  it("ブロックのクリックで編集へ遷移し、編集結果を全文へ反映、エディタ外 blur で確定表示へ戻る", () => {
    const { container } = render(<EditorHost initial={"# Title\n\nbody text"} />);
    fireEvent.click(container.querySelector('[data-block-index="1"]')!);
    const input = editorInput();
    expect(input.value).toBe("body text");
    expect(container.querySelectorAll(".nx-md-live-block")).toHaveLength(1);

    fireEvent.change(input, { target: { value: "body text!", selectionStart: 10 } });
    expect(currentValue()).toBe("# Title\n\nbody text!");

    // エディタ内の別ブロックへのフォーカス移動では確定しない
    fireEvent.blur(input, { relatedTarget: container.querySelector('[data-block-index="0"]') });
    expect(screen.queryByLabelText("prompt")).not.toBeNull();

    fireEvent.blur(input, { relatedTarget: screen.getByTestId("outside") });
    expect(screen.queryByLabelText("prompt")).toBeNull();
    expect(container.querySelectorAll(".nx-md-live-block")).toHaveLength(2);
  });

  it("先頭行の ArrowUp / 末尾行の ArrowDown で隣接ブロックへ移動する", () => {
    const { container } = render(<EditorHost initial={"# Title\n\nbody text"} />);
    fireEvent.click(container.querySelector('[data-block-index="1"]')!);
    fireEvent.keyDown(editorInput(), { key: "ArrowUp" });
    expect(editorInput().value).toBe("# Title\n\n");
    editorInput().setSelectionRange(2, 2);
    fireEvent.keyDown(editorInput(), { key: "ArrowDown" });
    expect(editorInput().value).toBe("body text");
    expect(currentValue()).toBe("# Title\n\nbody text");
  });

  it("IME 変換中はショートカットへ介入せず、Ctrl+B 太字囲みと Undo / Redo が動作する", () => {
    const { container } = render(<EditorHost initial="body text" />);
    fireEvent.click(container.querySelector('[data-block-index="0"]')!);
    const input = editorInput();
    input.setSelectionRange(0, 4);

    fireEvent.compositionStart(input);
    fireEvent.keyDown(input, { key: "b", ctrlKey: true });
    fireEvent.compositionEnd(input);
    fireEvent.keyDown(input, { key: "b", ctrlKey: true, keyCode: 229 });
    expect(currentValue()).toBe("body text");

    fireEvent.keyDown(input, { key: "b", ctrlKey: true });
    expect(currentValue()).toBe("**body** text");
    expect([input.selectionStart, input.selectionEnd]).toEqual([2, 6]);

    fireEvent.keyDown(input, { key: "z", ctrlKey: true });
    expect(currentValue()).toBe("body text");
    fireEvent.keyDown(input, { key: "z", ctrlKey: true, shiftKey: true });
    expect(currentValue()).toBe("**body** text");

    input.setSelectionRange(9, 13);
    fireEvent.keyDown(input, { key: "`", ctrlKey: true });
    expect(currentValue()).toBe("**body** `text`");
  });

  it("改行時にリストを自動継続し、空のマーカー行ではマーカーを解除する", () => {
    const { container } = render(<EditorHost initial="- item" />);
    fireEvent.click(container.querySelector('[data-block-index="0"]')!);
    const input = editorInput();

    fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
    expect(currentValue()).toBe("- item");

    fireEvent.keyDown(input, { key: "Enter" });
    expect(currentValue()).toBe("- item\n- ");
    expect(input.selectionStart).toBe(9);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(currentValue()).toBe("- item\n");

    fireEvent.change(input, { target: { value: "1. a", selectionStart: 4 } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(currentValue()).toBe("1. a\n2. ");

    fireEvent.change(input, { target: { value: "- [x] done", selectionStart: 10 } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(currentValue()).toBe("- [x] done\n- [ ] ");
  });

  it("親の onKeyDown が preventDefault した送信キーには編集補助を適用しない", () => {
    function SubmitHost() {
      const [value, setValue] = useState("- item");
      return (
        <ComposerMarkdownEditor
          value={value}
          onChange={setValue}
          mode="markdown_live"
          aria-label="prompt"
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.shiftKey) e.preventDefault();
          }}
        />
      );
    }
    const { container } = render(<SubmitHost />);
    fireEvent.click(container.querySelector('[data-block-index="0"]')!);
    fireEvent.keyDown(editorInput(), { key: "Enter" });
    expect(editorInput().value).toBe("- item");
    fireEvent.keyDown(editorInput(), { key: "Enter", shiftKey: true });
    expect(editorInput().value).toBe("- item\n- ");
  });
});

describe("isPathWithinAllowedRoots", () => {
  it("区切り境界・スラッシュ正規化・ドライブレター大小文字無視で判定する", () => {
    expect(isPathWithinAllowedRoots("/repo/src/a.ts", ["/repo"])).toBe(true);
    expect(isPathWithinAllowedRoots("/repo", ["/repo/"])).toBe(true);
    expect(isPathWithinAllowedRoots("/repo-evil/a.ts", ["/repo"])).toBe(false);
    expect(isPathWithinAllowedRoots("/repository", ["/repo"])).toBe(false);
    expect(isPathWithinAllowedRoots("C:\\work\\repo\\src\\a.ts", ["c:/work/repo"])).toBe(true);
    expect(isPathWithinAllowedRoots("c:/work/repo2/a.ts", ["C:\\work\\repo"])).toBe(false);
    expect(isPathWithinAllowedRoots("/repo/a.ts", [])).toBe(false);
    expect(isPathWithinAllowedRoots("/repo/a.ts", [""])).toBe(false);
  });
});

describe("useDesktopComposerFileDrop", () => {
  let listeners: Set<(payload: DesktopFileDropPayload) => void>;
  let unsubscribe: ReturnType<typeof vi.fn<() => void>>;
  let readDroppedFile: ReturnType<typeof vi.fn<(path: string) => Promise<DesktopDroppedFileContent>>>;
  let hitTarget: (x: number) => Element | null;

  const emit = (payload: DesktopFileDropPayload) =>
    act(() => {
      for (const listener of listeners) listener(payload);
    });

  beforeEach(() => {
    listeners = new Set();
    unsubscribe = vi.fn<() => void>();
    readDroppedFile = vi.fn<(path: string) => Promise<DesktopDroppedFileContent>>();
    hitTarget = () => null;
    window.__NEXUM_FILE_DROP__ = {
      onDropEvent: (cb) => {
        listeners.add(cb);
        return () => {
          listeners.delete(cb);
          unsubscribe();
        };
      },
    };
    window.__NEXUM_DESKTOP_SHELL__ = { readDroppedFile } as unknown as NexumDesktopShellBridge;
    Object.defineProperty(document, "elementFromPoint", {
      configurable: true,
      value: (x: number) => hitTarget(x),
    });
  });

  afterEach(() => {
    delete window.__NEXUM_FILE_DROP__;
    delete window.__NEXUM_DESKTOP_SHELL__;
    delete (document as { elementFromPoint?: unknown }).elementFromPoint;
  });

  function Pane(props: Partial<DesktopComposerFileDropOptions> & { sessionId: string }) {
    const { desktopDragActive } = useDesktopComposerFileDrop({
      allowedRoots: ["C:\\work\\repo"],
      onAddHostPaths: vi.fn(),
      onAddFiles: vi.fn(),
      onError: vi.fn(),
      ...props,
    });
    return (
      <div data-composer-session-id={props.sessionId} data-testid={`pane-${props.sessionId}`} data-active={String(desktopDragActive)}>
        <span data-testid={`inner-${props.sessionId}`} />
      </div>
    );
  }

  const active = (id: string) => screen.getByTestId(`pane-${id}`).getAttribute("data-active");

  it("2 分割表示では座標に該当するペインだけをハイライトし、leave で解除する", () => {
    render(
      <>
        <Pane sessionId="s1" />
        <Pane sessionId="s2" />
      </>,
    );
    hitTarget = (x) => screen.getByTestId(x < 100 ? "inner-s1" : "inner-s2");

    emit({ phase: "enter", x: 50, y: 10, items: [] });
    expect([active("s1"), active("s2")]).toEqual(["true", "false"]);
    emit({ phase: "over", x: 150, y: 10 });
    expect([active("s1"), active("s2")]).toEqual(["false", "true"]);
    emit({ phase: "leave" });
    expect([active("s1"), active("s2")]).toEqual(["false", "false"]);
  });

  it("単一ペインでは座標がコンポーザ外でもそのセッションへフォールバックする", () => {
    render(<Pane sessionId="s1" />);
    emit({ phase: "over", x: 500, y: 500 });
    expect(active("s1")).toBe("true");
  });

  it("ルート配下はゼロコピー HostPath、境界外ファイルは読み取りステージング、境界外フォルダはエラー案内する", async () => {
    const onAddHostPaths = vi.fn();
    const onAddFiles = vi.fn();
    const onError = vi.fn();
    const otherHostPaths = vi.fn();
    readDroppedFile.mockResolvedValue({
      fileName: "x.txt",
      mimeType: "text/plain",
      byteLength: 5,
      dataBase64: "aGVsbG8=",
    });
    render(
      <>
        <Pane sessionId="s1" onAddHostPaths={onAddHostPaths} onAddFiles={onAddFiles} onError={onError} />
        <Pane sessionId="s2" onAddHostPaths={otherHostPaths} />
      </>,
    );
    hitTarget = (x) => screen.getByTestId(x < 100 ? "inner-s1" : "inner-s2");

    emit({ phase: "enter", x: 50, y: 10 });
    emit({
      phase: "drop",
      x: 50,
      y: 10,
      items: [
        { path: "C:\\work\\repo\\src\\a.ts", name: "a.ts", isDirectory: false },
        { path: "c:/work/repo/docs", name: "docs", isDirectory: true },
        { path: "C:\\work\\repo-evil\\x.txt", name: "x.txt", isDirectory: false },
        { path: "D:\\outside", name: "outside", isDirectory: true },
      ],
    });

    expect(active("s1")).toBe("false");
    expect(otherHostPaths).not.toHaveBeenCalled();
    expect(onAddHostPaths).toHaveBeenCalledWith([
      { source: "host_path", path: "C:\\work\\repo\\src\\a.ts", kind: "text_file" },
      { source: "host_path", path: "c:/work/repo/docs", kind: "directory" },
    ]);
    expect(readDroppedFile).toHaveBeenCalledWith("C:\\work\\repo-evil\\x.txt");
    expect(onError).toHaveBeenCalledWith(expect.stringContaining("ワークスペース外のフォルダは直接添付できません。"));

    await waitFor(() => expect(onAddFiles).toHaveBeenCalledTimes(1));
    const [file] = onAddFiles.mock.calls[0][0] as File[];
    expect(file.name).toBe("x.txt");
    expect(file.type).toBe("text/plain");
    expect(file.size).toBe(5);
  });

  it("アンマウント後に遅延解決した読み取り結果は無視し、購読を解除する", async () => {
    let resolveRead: (value: DesktopDroppedFileContent) => void = () => {};
    readDroppedFile.mockReturnValue(new Promise((resolve) => (resolveRead = resolve)));
    const onAddFiles = vi.fn();
    const onError = vi.fn();
    const { unmount } = render(<Pane sessionId="s1" onAddFiles={onAddFiles} onError={onError} />);

    emit({ phase: "drop", x: 1, y: 1, items: [{ path: "/tmp/late.bin", name: "late.bin", isDirectory: false }] });
    unmount();
    expect(unsubscribe).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveRead({ fileName: "late.bin", mimeType: "", byteLength: 1, dataBase64: "AA==" });
      await Promise.resolve();
    });
    expect(onAddFiles).not.toHaveBeenCalled();
    expect(onError).not.toHaveBeenCalled();
  });

  it("ブラウザの HTML5 ドロップでフォルダを検知した場合はエラー案内し、通常ファイルだけ添付する", () => {
    const onAddFiles = vi.fn();
    const onDropError = vi.fn();
    function WebDropHost() {
      const { dropHandlers } = useComposerDropAndPaste({ onAddFiles, onDropError });
      return <div data-testid="web-drop" {...dropHandlers} />;
    }
    render(<WebDropHost />);
    const folder = new File([], "folder");
    const file = new File(["a"], "a.txt", { type: "text/plain" });
    fireEvent.drop(screen.getByTestId("web-drop"), {
      dataTransfer: {
        types: ["Files"],
        files: [folder, file],
        items: [
          { kind: "file", webkitGetAsEntry: () => ({ isDirectory: true }), getAsFile: () => folder },
          { kind: "file", webkitGetAsEntry: () => ({ isDirectory: false }), getAsFile: () => file },
        ],
      },
    });
    expect(onDropError).toHaveBeenCalledWith(
      "ブラウザではフォルダの直接ドロップに対応していません。「フォルダを添付」ボタンを使用してください。",
    );
    expect(onAddFiles).toHaveBeenCalledWith([file]);
  });
});
