import { readFileSync } from "node:fs";
import { createRef, useState, type Ref } from "react";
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
import { ComposerMarkdownEditor, type ComposerMarkdownEditorHandle } from "./ComposerMarkdownEditor";
import type { ComposerInputMode } from "./promptSettingsStore";
import { ModelPickerPopover, type ModelPickerOption } from "./ModelPickerPopover";
import { PermissionModePicker } from "./PermissionModePicker";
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
    fireEvent.click(screen.getByRole("button", { name: "shot.png" }));
    expect(screen.getByRole("dialog", { name: "shot.png" }).querySelector("img")?.getAttribute("src")).toBe("blob:preview-1");
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "shot.png を削除" }));
    expect(onRemove).toHaveBeenCalledWith("att-1");
  });

  it("動画の拡大表示からビューアを開き、ファイルとフォルダは直接開く", () => {
    const open = vi.fn();
    const pause = vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => {});
    const { container } = render(
      <AttachmentBar attachments={[
        { id: "1", kind: "binary_file", displayName: "clip.mp4", previewUrl: "blob:clip", stagedPath: "./clip.mp4" },
        { id: "2", kind: "text_file", displayName: "a.txt", byteLength: 4096, stagedPath: "./a.txt" },
        { id: "3", kind: "directory", displayName: "src", hostPath: "./src" },
      ]} onOpenFile={open} onAddFiles={vi.fn()} onRemove={vi.fn()} />,
    );
    expect(screen.getByText("4.0 KB")).toBeTruthy();
    expect(container.querySelector(".rm-media-play-overlay")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "clip.mp4" }));
    expect(screen.getByRole("dialog").querySelector("video[controls]")).toBeTruthy();
    expect(open).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "ファイルビューア" }));
    expect(open).toHaveBeenCalledWith({ path: "./clip.mp4" });
    for (const name of ["a.txt", "src"]) {
      fireEvent.click(screen.getByRole("button", { name }));
      expect(open).toHaveBeenLastCalledWith({ path: "./" + name });
    }
    pause.mockRestore();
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

    // トリガには選択中モデルと推論レベルを常に示す
    const trigger = screen.getByRole("button", { name: /Claude Sonnet 4\.6/ });
    expect(trigger.querySelector(".nx-model-picker-reasoning-pill")?.textContent).toBe("Medium");
    expect(trigger.getAttribute("title")).toBe("Claude Sonnet 4.6 · 思考レベル: Medium");

    // トリガボタンからポップオーバーを開く
    fireEvent.click(trigger);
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
    expect(onSelectModel).toHaveBeenCalledWith("gemini-2.5-pro", expect.objectContaining({ id: "gemini-2.5-pro" }));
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

    // 実行中かつ途中ステアリング非対応の待機状態表示（paused=false のときのみ表示）
    rerender(
      <PromptQueueBar
        items={items}
        waitingTurnCompletion
        onInterruptNow={onInterruptNow}
        onEdit={onEdit}
        onCancel={onCancel}
      />,
    );
    const waitingEl = screen.getByRole("status");
    expect(waitingEl.getAttribute("data-queue-waiting")).toBe("true");
    expect(waitingEl.textContent).toContain("実行中");
    expect(waitingEl.textContent).toContain("今すぐ反映");

    rerender(
      <PromptQueueBar
        items={items}
        paused
        waitingTurnCompletion
        onInterruptNow={onInterruptNow}
        onEdit={onEdit}
        onCancel={onCancel}
        onResume={onResume}
      />,
    );
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("本文が空で添付のみのキュー項目は添付ファイル名一覧を表示する", () => {
    render(
      <PromptQueueBar
        items={[
          {
            id: "q-attach-only",
            prompt: "",
            attachments: [
              { id: "a-1", displayName: "screen.png", kind: "image" },
              { id: "a-2", displayName: "spec.md", kind: "text_file" },
            ],
            createdAtMs: 1000,
          },
        ]}
        onInterruptNow={vi.fn()}
        onEdit={vi.fn()}
        onCancel={vi.fn()}
      />,
    );

    const textEl = document.querySelector(".nx-queue-text");
    expect(textEl?.textContent).toBe("screen.png, spec.md");
    expect(textEl?.getAttribute("title")).toBe("screen.png, spec.md");
  });
});

function EditorHost({
  initial,
  mode = "markdown_live",
  editorRef,
}: {
  initial: string;
  mode?: ComposerInputMode;
  editorRef?: Ref<ComposerMarkdownEditorHandle>;
}) {
  const [value, setValue] = useState(initial);
  const [current, setCurrent] = useState<ComposerInputMode>(mode);
  return (
    <div>
      <ComposerMarkdownEditor
        ref={editorRef}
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
const liveInputs = () => [...document.querySelectorAll<HTMLTextAreaElement>(".nx-live-input")];
const liveKinds = () => [...document.querySelectorAll<HTMLElement>(".nx-live-block")].map((el) => el.dataset.kind);
const typeInto = (input: HTMLTextAreaElement, value: string, caret = value.length) =>
  fireEvent.change(input, { target: { value, selectionStart: caret, selectionEnd: caret } });
const pressAt = (input: HTMLTextAreaElement, caret: number, init: Parameters<typeof fireEvent.keyDown>[1]) => {
  input.setSelectionRange(caret, caret);
  fireEvent.keyDown(input, init);
};

describe("ComposerMarkdownEditor", () => {
  function renderLines(initial = "abc\n- def") {
    const ref = createRef<ComposerMarkdownEditorHandle>();
    render(<EditorHost initial={initial} editorRef={ref} />);
    return ref.current!;
  }

  it("Shift と矢印で選択を伸縮し、同じ行に戻ると逆方向も textarea に引き継ぐ", () => {
    const editor = renderLines();
    const [first, second] = liveInputs();
    act(() => editor.setSelection(1, 3));
    const shift = (key: string) => fireEvent.keyDown(document.activeElement!, { key, shiftKey: true });
    shift("ArrowRight");
    expect(editor.getSelection()).toEqual({ start: 1, end: 6 });
    shift("ArrowRight");
    expect(editor.getSelection().end).toBe(7);
    shift("ArrowUp");
    expect(document.activeElement).toBe(first);
    expect([first.selectionStart, first.selectionEnd]).toEqual([1, 1]);
    expect(document.querySelector(".nx-live-mirror")).toBeNull();
    shift("ArrowDown");
    expect(editor.getSelection()).toEqual({ start: 1, end: 7 });
    fireEvent.keyDown(second, { key: "ArrowRight" });
    expect(editor.getSelection()).toEqual({ start: 7, end: 7 });
    second.setSelectionRange(0, 2, "backward");
    shift("ArrowLeft");
    expect(editor.getSelection()).toEqual({ start: 3, end: 8 });
    shift("ArrowRight");
    expect([second.selectionStart, second.selectionEnd, second.selectionDirection]).toEqual([0, 2, "backward"]);
  });

  it("Shift+Home/End で隣の行まで選び、Ctrl/Cmd+A で構文を含む全文を選ぶ", () => {
    const editor = renderLines("# abc\n- def");
    const [first, second] = liveInputs();
    act(() => editor.setSelection(5));
    fireEvent.keyDown(first, { key: "End", shiftKey: true });
    expect(editor.getSelection()).toEqual({ start: 5, end: 11 });
    fireEvent.keyDown(second, { key: "Home", shiftKey: true });
    expect(editor.getSelection().end).toBe(8);
    fireEvent.keyDown(second, { key: "Home", shiftKey: true });
    expect([first.selectionStart, first.selectionEnd]).toEqual([0, 3]);
    for (const mod of [{ ctrlKey: true }, { metaKey: true }]) {
      fireEvent.keyDown(document.activeElement!, { key: "a", ...mod });
      expect(editor.getSelection()).toEqual({ start: 0, end: 11 });
      expect([...document.querySelectorAll(".nx-live-sel")].map((el) => el.textContent)).toEqual(["abc", "def"]);
    }
  });

  it.each(["Home", "ArrowLeft"])("Shift+%s と Shift+ArrowRight で先頭記号を一度に選択・解除する", (key) => {
    const editor = renderLines("* abc\n- def");
    act(() => editor.setSelection(11, 2));
    const row = editorInput().closest(".nx-live-block")!;
    fireEvent.keyDown(editorInput(), { key, shiftKey: true });
    expect(editor.getSelection()).toEqual({ start: 0, end: 11 });
    expect(row.getAttribute("data-prefix-selected")).toBe("true");
    fireEvent.keyDown(editorInput(), { key: "ArrowRight", shiftKey: true });
    expect(editor.getSelection()).toEqual({ start: 2, end: 11 });
    expect(row.hasAttribute("data-prefix-selected")).toBe(false);
  });

  describe("リストのマウス選択", () => {
    const layout = () => {
      const rows = [...document.querySelectorAll(".nx-live-block")];
      const surface = rows[0].parentElement!;
      vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
        if (this === surface) return new DOMRect(0, 0, 160, 80);
        const index = rows.indexOf(this.closest(".nx-live-block")!);
        return new DOMRect(this === rows[index] ? 0 : 40, 5 + index * 22, 100, 20);
      });
      return { rows, surface };
    };
    const at = (clientX: number, clientY: number) => ({ clientX, clientY, buttons: 1 });

    afterEach(() => {
      vi.restoreAllMocks();
    });

    it("ガターから同一行、行間、ネスト余白を通って下へ選択し、Shift+クリックで伸縮する", () => {
      const editor = renderLines("* abc\n  1. def\n末尾");
      const { rows, surface } = layout();
      const gutter = rows[0].querySelector(".nx-live-gutter")!;
      expect(fireEvent.mouseDown(gutter, at(10, 10))).toBe(false);
      fireEvent.mouseMove(rows[0], at(150, 10));
      expect(editor.getSelection()).toEqual({ start: 0, end: 5 });
      fireEvent.mouseMove(surface, at(5, 25.5));
      expect(editor.getSelection().end).toBe(5);
      fireEvent.mouseMove(surface, at(5, 26.5));
      expect(editor.getSelection().end).toBe(6);
      fireEvent.mouseMove(surface, at(5, 30));
      expect(editor.getSelection().end).toBe(6);
      fireEvent.mouseUp(surface);
      fireEvent.mouseDown(liveInputs()[2], { ...at(130, 55), shiftKey: true });
      expect(editor.getSelection()).toEqual({ start: 0, end: 17 });
      fireEvent.mouseDown(surface, { ...at(5, 30), shiftKey: true });
      expect(editor.getSelection().end).toBe(6);
      fireEvent.mouseDown(surface, at(5, 30));
      fireEvent.mouseMove(gutter, at(10, 10));
      fireEvent.mouseUp(surface);
      expect(editor.getSelection()).toEqual({ start: 0, end: 6 });
      fireEvent.mouseDown(gutter, at(10, 10));
      fireEvent.mouseUp(gutter);
      fireEvent.mouseDown(liveInputs()[2], { ...at(130, 55), shiftKey: true });
      expect(editor.getSelection()).toEqual({ start: 0, end: 17 });
    });

    it("本文内の初回移動で起点を固定し、枠外でヒットしなくても上下に追従する", () => {
      const editor = renderLines("+ abc\n  - def\n1) ghi");
      const { surface } = layout();
      const middle = liveInputs()[1];
      act(() => editor.setSelection(11));
      expect(fireEvent.mouseDown(middle, at(50, 30))).toBe(true);
      fireEvent.mouseMove(middle, at(60, 30));
      middle.setSelectionRange(0, 3);
      const original = Object.getOwnPropertyDescriptor(document, "elementFromPoint");
      Object.defineProperty(document, "elementFromPoint", { configurable: true, value: () => null });
      try {
        fireEvent.mouseMove(middle, at(100, 90));
        expect(surface.scrollTop).toBe(10);
        expect(editor.getSelection()).toEqual({ start: 11, end: 20 });
        expect(middle.selectionStart).toBe(middle.selectionEnd);
        fireEvent.mouseMove(middle, at(100, -5));
        expect(surface.scrollTop).toBe(5);
        expect(editor.getSelection()).toEqual({ start: 0, end: 11 });
      } finally {
        fireEvent.mouseUp(surface);
        if (original) Object.defineProperty(document, "elementFromPoint", original);
        else Reflect.deleteProperty(document, "elementFromPoint");
      }
    });

    it("末尾余白から上へ選択でき、チェックボックスはトグルを維持する", () => {
      const editor = renderLines("- [ ] a\n- ");
      const { surface, rows } = layout();
      const check = screen.getByRole("checkbox");
      fireEvent.mouseDown(check);
      fireEvent.click(check);
      expect(currentValue()).toBe("- [x] a\n- ");
      fireEvent.mouseDown(surface, at(5, 75));
      expect(editor.getSelection()).toEqual({ start: 10, end: 10 });
      fireEvent.mouseMove(rows[0], at(35, 10));
      fireEvent.mouseUp(surface);
      expect(editor.getSelection()).toEqual({ start: 0, end: 10 });
    });

    it.each(["*", "-"])("%s からの選択を原文でコピーし、削除・置換後に空項目を残さず戻す", (marker) => {
      const text = marker + " abc\n- def";
      const editor = renderLines(text);
      const { rows } = layout();
      const clipboardData = { setData: vi.fn(), getData: () => "置換" };
      act(() => editor.setSelection(text.length));
      fireEvent.mouseDown(rows[0].querySelector(".nx-live-gutter")!, { ...at(10, 10), shiftKey: true });
      fireEvent.copy(document.activeElement!, { clipboardData });
      expect(clipboardData.setData).toHaveBeenCalledWith("text/plain", text);
      for (const key of ["cut", "Backspace", "Delete", "paste", "X"]) {
        if (key !== "cut") act(() => editor.setSelection(0, text.length));
        if (key === "cut") fireEvent.cut(document.activeElement!, { clipboardData });
        else if (key === "paste") fireEvent.paste(document.activeElement!, { clipboardData });
        else fireEvent.keyDown(document.activeElement!, { key });
        expect(currentValue()).toBe(key === "paste" ? "置換" : key === "X" ? "X" : "");
        expect(liveKinds()).toEqual(["paragraph"]);
        fireEvent.keyDown(document.activeElement!, { key: "z", ctrlKey: true });
        expect(currentValue()).toBe(text);
      }
      expect(clipboardData.setData).toHaveBeenCalledTimes(2);
    });
  });

  it("横断ドラッグ中だけ入力欄のヒット判定を外し、通常クリックと外部フォーカスで解除する", () => {
    const editor = renderLines();
    const [first, second] = liveInputs();
    act(() => editor.setSelection(1));
    fireEvent.mouseDown(first);
    fireEvent.mouseMove(first, { buttons: 1 });
    expect(document.querySelector(".nx-live-mirror")).toBeNull();
    fireEvent.mouseMove(second, { buttons: 1 });
    expect(document.querySelector(".is-cross-selecting")).not.toBeNull();
    fireEvent.mouseUp(second);
    expect(document.querySelector(".is-cross-selecting")).toBeNull();
    expect(editor.getSelection()).toEqual({ start: 1, end: 9 });
    fireEvent.mouseDown(second);
    fireEvent.mouseUp(second);
    expect(document.querySelector(".nx-live-mirror")).toBeNull();
    second.setSelectionRange(2, 2);
    fireEvent.mouseDown(first, { shiftKey: true });
    fireEvent.mouseUp(first);
    expect(editor.getSelection()).toEqual({ start: 0, end: 8 });
    act(() => screen.getByTestId("outside").focus());
    expect(editor.getSelection()).toEqual({ start: 0, end: 0 });
    expect(document.querySelector(".nx-live-mirror")).toBeNull();
  });

  it("ドラッグ中に選択マークの内側を指しても行頭からの文字位置で伸縮する", () => {
    const editor = renderLines();
    const [first, second] = liveInputs();
    act(() => editor.setSelection(2));
    fireEvent.mouseDown(first);
    fireEvent.mouseMove(second, { buttons: 1 });
    const mark = second.parentElement!.querySelector("mark")!;
    const original = Object.getOwnPropertyDescriptor(document, "caretPositionFromPoint");
    Object.defineProperty(document, "caretPositionFromPoint", {
      configurable: true,
      value: () => ({ offsetNode: mark.firstChild, offset: 1 }),
    });
    try {
      fireEvent.mouseMove(mark, { buttons: 1 });
      expect(editor.getSelection()).toEqual({ start: 2, end: 7 });
      expect(mark.textContent).toBe("d");
    } finally {
      fireEvent.mouseUp(second);
      if (original) Object.defineProperty(document, "caretPositionFromPoint", original);
      else Reflect.deleteProperty(document, "caretPositionFromPoint");
    }
  });

  it("ハンドルで指定した範囲を原文でコピー・切り取りし、複数行ペーストを一度で戻す", () => {
    const editor = renderLines();
    const clipboardData = { setData: vi.fn(), getData: () => "X\r\nY" };
    act(() => editor.setSelection(1, 8));
    fireEvent.copy(document.activeElement!, { clipboardData });
    expect(clipboardData.setData).toHaveBeenCalledWith("text/plain", "bc\n- de");
    fireEvent.cut(document.activeElement!, { clipboardData });
    expect(clipboardData.setData).toHaveBeenCalledTimes(2);
    expect(currentValue()).toBe("af");
    fireEvent.keyDown(editorInput(), { key: "z", ctrlKey: true });
    expect(currentValue()).toBe("abc\n- def");
    act(() => editor.setSelection(1, 8));
    fireEvent.paste(document.activeElement!, { clipboardData });
    expect(currentValue()).toBe("aX\nYf");
    fireEvent.keyDown(document.activeElement!, { key: "z", ctrlKey: true });
    expect(currentValue()).toBe("abc\n- def");
  });

  it.each([
    ["Backspace", "af"], ["Delete", "af"], ["X", "aXf"],
    ["b", "a**bc\n- de**f"], ["`", "a`bc\n- de`f"],
  ])("横断選択に %s を適用し、一度で戻す", (key, expected) => {
    const editor = renderLines();
    act(() => editor.setSelection(1, 8));
    fireEvent.keyDown(document.activeElement!, { key, ctrlKey: key === "b" || key === "`" });
    expect(currentValue()).toBe(expected);
    fireEvent.keyDown(document.activeElement!, { key: "z", ctrlKey: true });
    expect(currentValue()).toBe("abc\n- def");
  });

  it("横断範囲を IME で上書きしても編集中の DOM を維持し、変換をまとめて戻す", () => {
    const editor = renderLines();
    act(() => editor.setSelection(1, 8));
    const input = liveInputs()[1];
    fireEvent.compositionStart(input);
    expect(editorInput()).toBe(input);
    expect(input.selectionStart).toBe(1);
    typeInto(input, "aかf", 2);
    typeInto(input, "a蚊f", 2);
    fireEvent.compositionEnd(input);
    expect(currentValue()).toBe("a蚊f");
    fireEvent.keyDown(input, { key: "z", ctrlKey: true });
    expect(currentValue()).toBe("abc\n- def");
  });

  it("markdown_live ⇔ raw の切替で 1 文字も欠損せず、構文記号を隠して行ごとに装飾する", () => {
    const initial = "# Title\n\n- a\n1. b\n> q\n```ts\nx\n```\nbody  text\n\n";
    render(<EditorHost initial={initial} />);
    expect(liveKinds()).toEqual([
      "heading",
      "paragraph",
      "bullet_item",
      "ordered_item",
      "blockquote",
      "code_fence",
      "paragraph",
      "paragraph",
      "paragraph",
    ]);
    expect(liveInputs().map((el) => el.value)).toEqual(["Title", "", "a", "b", "q", "x", "body  text", "", ""]);
    expect(document.querySelector(".nx-live-block[data-kind='heading']")!.getAttribute("data-level")).toBe("1");
    expect([...document.querySelectorAll(".nx-live-gutter")].map((el) => el.textContent)).toEqual(["•", "1."]);
    expect(document.querySelector(".nx-live-lang")!.textContent).toBe("ts");
    expect(document.querySelector("[contenteditable]")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Raw" }));
    expect(editorInput().value).toBe(initial);
    typeInto(editorInput(), `${initial}tail`);
    fireEvent.click(screen.getByRole("button", { name: "Markdown" }));
    expect(currentValue()).toBe(`${initial}tail`);
    expect(liveInputs().at(-1)!.value).toBe("tail");
  });

  it("空の入力では 1 つの textarea とプレースホルダを表示する", () => {
    render(<EditorHost initial="" />);
    expect(liveInputs()).toHaveLength(1);
    expect(editorInput().placeholder).toBe("入力");
  });

  it("「# 」入力の瞬間に同じ textarea のまま見出しへ変換し、Ctrl+Z で記号付きの段落へ戻す", () => {
    render(<EditorHost initial="" />);
    const input = editorInput();
    typeInto(input, "#");
    expect(liveKinds()).toEqual(["paragraph"]);
    typeInto(input, "# ");
    expect(liveKinds()).toEqual(["heading"]);
    expect(editorInput()).toBe(input);
    expect(input.value).toBe("");
    expect(document.activeElement).toBe(input);
    typeInto(input, "あ");
    expect(currentValue()).toBe("# あ");

    for (const [typed, level] of [
      ["## ", "2"],
      ["### ", "3"],
    ] as const) {
      pressAt(input, 0, { key: "Backspace" });
      typeInto(input, "");
      typeInto(input, typed);
      expect(document.querySelector(".nx-live-block")!.getAttribute("data-level")).toBe(level);
    }

    cleanup();
    render(<EditorHost initial="" />);
    typeInto(editorInput(), "# ");
    fireEvent.keyDown(editorInput(), { key: "z", ctrlKey: true });
    expect(liveKinds()).toEqual(["paragraph"]);
    expect(editorInput().value).toBe("# ");
    expect(currentValue()).toBe("# ");
    // 戻した記号は続けて打鍵しても再変換しない
    typeInto(editorInput(), "# a");
    expect(liveKinds()).toEqual(["paragraph"]);
    fireEvent.keyDown(editorInput(), { key: "z", ctrlKey: true, shiftKey: true });
    expect(liveKinds()).toEqual(["paragraph"]);
  });

  it("引用・箇条書き・番号付き・タスク・コードフェンスも入力即時にライブ表示へ変換する", () => {
    render(<EditorHost initial="" />);
    const input = editorInput();
    const cases = [
      ["> ", "blockquote"],
      ["- ", "bullet_item"],
      ["* ", "bullet_item"],
      ["7. ", "ordered_item"],
    ] as const;
    for (const [typed, kind] of cases) {
      typeInto(input, typed);
      expect(liveKinds()).toEqual([kind]);
      fireEvent.keyDown(input, { key: "Backspace" });
      expect(liveKinds()).toEqual(["paragraph"]);
      typeInto(input, "");
    }

    typeInto(input, "- ");
    typeInto(input, "[ ] ");
    expect(liveKinds()).toEqual(["task_item"]);
    expect(currentValue()).toBe("- [ ] ");
    const checkbox = document.querySelector<HTMLInputElement>(".nx-live-check")!;
    fireEvent.click(checkbox);
    expect(currentValue()).toBe("- [x] ");
    expect(document.querySelector<HTMLInputElement>(".nx-live-check")!.checked).toBe(true);

    fireEvent.keyDown(input, { key: "Backspace" });
    typeInto(input, "```py ");
    expect(liveKinds()).toEqual(["code_fence"]);
    expect(document.querySelector(".nx-live-lang")!.textContent).toBe("py");
    expect(currentValue()).toBe("```py\n\n```");
  });

  it("IME 変換中は入力ルール・改行・ショートカットへ介入せず、確定時に評価する", () => {
    render(<EditorHost initial="" />);
    const input = editorInput();
    fireEvent.compositionStart(input);
    typeInto(input, "# あ");
    expect(liveKinds()).toEqual(["paragraph"]);
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    fireEvent.keyDown(input, { key: "b", ctrlKey: true, keyCode: 229 });
    expect(currentValue()).toBe("# あ");
    fireEvent.compositionEnd(input);
    expect(liveKinds()).toEqual(["heading"]);
    expect(editorInput()).toBe(input);
    expect(input.value).toBe("あ");
    expect(currentValue()).toBe("# あ");
  });

  it("IME 確定で構造変換した直後に旧値のままの遅延 input が届いても記号を二重化しない", () => {
    render(<EditorHost initial="" />);
    for (const [raw, kind, content] of [
      ["# 見出し", "heading", "見出し"],
      ["- 項目", "bullet_item", "項目"],
    ] as const) {
      const input = editorInput();
      fireEvent.compositionStart(input);
      typeInto(input, raw);
      fireEvent.compositionEnd(input);
      expect(liveKinds()).toEqual([kind]);
      // macOS WKWebView: compositionend の後に変換前の DOM 値で input が届く
      typeInto(input, raw);
      expect(liveKinds()).toEqual([kind]);
      expect(input.value).toBe(content);
      expect(currentValue()).toBe(raw);
      // 通常の編集は妨げない
      typeInto(input, `${content}を`);
      expect(currentValue()).toBe(`${raw}を`);
      pressAt(input, 0, { key: "Backspace" });
      typeInto(input, "");
    }
  });

  it("IME 変換中の改行では分割せず、確定時に複数行を行ブロックへ分割する", () => {
    render(<EditorHost initial="" />);
    const input = editorInput();
    fireEvent.compositionStart(input);
    typeInto(input, "あ\n- い");
    expect(liveKinds()).toEqual(["paragraph"]);
    fireEvent.compositionEnd(input);
    expect(liveKinds()).toEqual(["paragraph", "bullet_item"]);
    expect(currentValue()).toBe("あ\n- い");
    typeInto(input, "あ\n- い");
    expect(liveKinds()).toEqual(["paragraph", "bullet_item"]);
    expect(currentValue()).toBe("あ\n- い");
  });

  it("入力ルール変換と改行分割を Ctrl+Z で直前の状態・カーソル位置へ戻す", () => {
    render(<EditorHost initial="" />);
    typeInto(editorInput(), "# ");
    fireEvent.keyDown(editorInput(), { key: "z", ctrlKey: true });
    expect(editorInput().value).toBe("# ");
    expect(editorInput().selectionStart).toBe(2);

    cleanup();
    render(<EditorHost initial="ab" />);
    typeInto(editorInput(), "a\nb", 2);
    expect(liveKinds()).toEqual(["paragraph", "paragraph"]);
    fireEvent.keyDown(liveInputs()[1], { key: "z", ctrlKey: true });
    expect(liveKinds()).toEqual(["paragraph"]);
    expect(currentValue()).toBe("ab");
  });

  it("改行でリストを自動継続し、空項目ではリストを終了して段落へ戻す", () => {
    render(<EditorHost initial="- item" />);
    let [input] = liveInputs();

    pressAt(input, 4, { key: "Enter", keyCode: 229 });
    expect(currentValue()).toBe("- item");

    pressAt(input, 4, { key: "Enter" });
    expect(currentValue()).toBe("- item\n- ");
    expect(liveKinds()).toEqual(["bullet_item", "bullet_item"]);
    expect(document.activeElement).toBe(liveInputs()[1]);

    pressAt(liveInputs()[1], 0, { key: "Enter" });
    expect(currentValue()).toBe("- item\n");
    expect(liveKinds()).toEqual(["bullet_item", "paragraph"]);

    cleanup();
    render(<EditorHost initial={"1. a\n2. b\n3. c"} />);
    [input] = liveInputs();
    pressAt(input, 1, { key: "Enter" });
    expect(currentValue()).toBe("1. a\n2. \n3. b\n4. c");
    expect(document.activeElement).toBe(liveInputs()[1]);

    cleanup();
    render(<EditorHost initial={"- [x] done\n> quote"} />);
    pressAt(liveInputs()[0], 2, { key: "Enter" });
    expect(currentValue()).toBe("- [x] do\n- [ ] ne\n> quote");
    pressAt(liveInputs()[2], 5, { key: "Enter" });
    expect(currentValue()).toBe("- [x] do\n- [ ] ne\n> quote\n> ");
    pressAt(liveInputs()[3], 0, { key: "Enter" });
    expect(currentValue()).toBe("- [x] do\n- [ ] ne\n> quote\n");
  });

  it("段落・見出しの改行は textarea 標準の改行を再分解して次行を段落にし、複数行ペーストも再分解する", () => {
    render(<EditorHost initial="# Title" />);
    const [input] = liveInputs();
    pressAt(input, 5, { key: "Enter" });
    expect(currentValue()).toBe("# Title");
    typeInto(input, "Title\n", 6);
    expect(liveKinds()).toEqual(["heading", "paragraph"]);
    expect(document.activeElement).toBe(liveInputs()[1]);

    typeInto(liveInputs()[1], "x\n- a\n```\ncode", 15);
    expect(currentValue()).toBe("# Title\nx\n- a\n```\ncode");
    expect(liveKinds()).toEqual(["heading", "paragraph", "bullet_item", "code_fence"]);
    expect(document.activeElement).toBe(liveInputs()[3]);
    expect(liveInputs()[3].selectionStart).toBe(4);
  });

  it("「```言語」+ Enter でコードブロックへ変換し、ブロック内の改行は保持、末尾の ArrowDown で抜ける", () => {
    render(<EditorHost initial="" />);
    typeInto(editorInput(), "```js");
    expect(liveKinds()).toEqual(["paragraph"]);
    pressAt(liveInputs()[0], 5, { key: "Enter" });
    expect(currentValue()).toBe("```js\n\n```");
    expect(liveKinds()).toEqual(["code_fence"]);
    const code = liveInputs()[0];
    expect(document.activeElement).toBe(code);

    typeInto(code, "a\nb");
    expect(liveKinds()).toEqual(["code_fence"]);
    expect(currentValue()).toBe("```js\na\nb\n```");
    pressAt(code, 3, { key: "ArrowDown" });
    expect(liveKinds()).toEqual(["code_fence", "paragraph"]);
    expect(currentValue()).toBe("```js\na\nb\n```\n");
    expect(document.activeElement).toBe(liveInputs()[1]);

    pressAt(liveInputs()[1], 0, { key: "Backspace" });
    expect(currentValue()).toBe("```js\na\nb\n```");
    pressAt(liveInputs()[0], 0, { key: "Backspace" });
    expect(liveKinds()).toEqual(["paragraph", "paragraph"]);
    expect(currentValue()).toBe("a\nb");
  });

  it("行頭 Backspace は装飾解除・段落の結合を行い、ArrowUp / ArrowDown で行間を移動する", () => {
    render(<EditorHost initial={"- a\nb"} />);
    pressAt(liveInputs()[1], 0, { key: "Backspace" });
    expect(currentValue()).toBe("- ab");
    expect(document.activeElement).toBe(liveInputs()[0]);
    expect(liveInputs()[0].selectionStart).toBe(1);
    pressAt(liveInputs()[0], 0, { key: "Backspace" });
    expect(currentValue()).toBe("ab");
    typeInto(liveInputs()[0], "a\n> b", 1);
    pressAt(liveInputs()[0], 1, { key: "Delete" });
    expect(currentValue()).toBe("ab");
    expect(liveInputs()[0].selectionStart).toBe(1);

    cleanup();
    render(<EditorHost initial={"# T\nbody"} />);
    pressAt(liveInputs()[1], 2, { key: "ArrowUp" });
    expect(document.activeElement).toBe(liveInputs()[0]);
    expect(liveInputs()[0].selectionStart).toBe(1);
    pressAt(liveInputs()[0], 0, { key: "ArrowDown" });
    expect(document.activeElement).toBe(liveInputs()[1]);
    expect(liveInputs()[1].selectionStart).toBe(0);
    expect(currentValue()).toBe("# T\nbody");
  });

  it("Ctrl+B / Ctrl+` で選択範囲を囲み、Undo / Redo できる", () => {
    render(<EditorHost initial="body text" />);
    const input = editorInput();
    input.setSelectionRange(0, 4);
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
    render(<SubmitHost />);
    pressAt(editorInput(), 4, { key: "Enter" });
    expect(liveInputs()).toHaveLength(1);
    pressAt(editorInput(), 4, { key: "Enter", shiftKey: true });
    expect(liveInputs().map((el) => el.value)).toEqual(["item", ""]);
  });

  it("ハンドルの focus / setSelection / getSelection と onChange / onSelect が全文基準のオフセットで動作する", () => {
    const handle = createRef<ComposerMarkdownEditorHandle>();
    const onChange = vi.fn();
    const onSelect = vi.fn();
    const onFocus = vi.fn();
    const onBlur = vi.fn();
    const textareaRef = createRef<HTMLTextAreaElement>();
    const { rerender } = render(
      <ComposerMarkdownEditor
        ref={handle}
        value={"# Title\n- item"}
        onChange={onChange}
        onSelect={onSelect}
        onFocus={onFocus}
        onBlur={onBlur}
        textareaRef={textareaRef}
        mode="markdown_live"
        aria-label="prompt"
      />,
    );
    act(() => handle.current!.setSelection(12, 14));
    const second = liveInputs()[1];
    expect(document.activeElement).toBe(second);
    expect([second.selectionStart, second.selectionEnd]).toEqual([2, 4]);
    expect(handle.current!.getSelection()).toEqual({ start: 12, end: 14 });
    expect(textareaRef.current).toBe(second);
    expect(onFocus).toHaveBeenCalledTimes(1);

    typeInto(second, "items", 5);
    expect(onChange).toHaveBeenLastCalledWith("# Title\n- items", 15);
    second.setSelectionRange(1, 1);
    fireEvent.select(second);
    expect(onSelect).toHaveBeenLastCalledWith(11, 11);

    // 親が値を差し替えても編集中の行の textarea は維持する（@ 補完の差し込みなど）
    rerender(
      <ComposerMarkdownEditor
        ref={handle}
        value={"# Title\n- item @src/main.rs "}
        onChange={onChange}
        mode="markdown_live"
        aria-label="prompt"
      />,
    );
    expect(liveInputs()[1]).toBe(second);
    act(() => handle.current!.setSelection("# Title\n- item @src/main.rs ".length));
    expect(second.selectionStart).toBe("item @src/main.rs ".length);

    fireEvent.blur(second, { relatedTarget: liveInputs()[0] });
    expect(onBlur).not.toHaveBeenCalled();
    act(() => handle.current!.focus());
    expect(document.activeElement).toBe(second);
  });

  it("Raw モードでは単一 textarea で選択範囲の設定とキー入力の委譲を行う", () => {
    const handle = createRef<ComposerMarkdownEditorHandle>();
    const onKeyDown = vi.fn();
    render(
      <ComposerMarkdownEditor ref={handle} value={"# a\nb"} onChange={() => {}} onKeyDown={onKeyDown} mode="raw" aria-label="prompt" />,
    );
    act(() => handle.current!.setSelection(4));
    expect(editorInput().selectionStart).toBe(4);
    fireEvent.keyDown(editorInput(), { key: "Enter" });
    expect(onKeyDown).toHaveBeenCalledTimes(1);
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
      <div data-session-id={props.sessionId} data-testid={`pane-${props.sessionId}`} data-active={String(desktopDragActive)}>
        <span data-testid={`inner-${props.sessionId}`} />
        <div data-composer-session-id={props.sessionId} />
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

describe("ComposerMarkdownEditor の行間", () => {
  it("高さ追従用の複製はゼロ幅スペースで終端し、空行も 1 行高を保つ", () => {
    render(<EditorHost initial={"abc\n\n- item"} />);
    const fields = [...document.querySelectorAll<HTMLElement>(".nx-live-field")].map((el) => el.dataset.value);
    expect(fields).toEqual(["abc​", "​", "item​"]);
    expect(fields.every((v) => !v!.endsWith(" "))).toBe(true);
    expect(document.querySelector<HTMLElement>(".nx-md-live-blocks")!.style.minHeight).toBe("");
  });

  it("入力欄全体の textarea 寸法がライブ編集の行ごとの textarea へ当たらない", () => {
    const dockCss = readFileSync("src/views/workspace-dock.css", "utf8");
    expect(dockCss).not.toMatch(/\.composer textarea\s*\{/);
    expect(dockCss).toMatch(/\.composer textarea:not\(\.nx-live-input\)\s*\{[^}]*min-height: 56px/);
    const liveRule = dockCss.match(/\.composer \.nx-md-live-blocks \.nx-live-input\s*\{([^}]*)\}/)?.[1] ?? "";
    for (const decl of ["min-height: 0", "padding: 0", "border: 0", "resize: none", "line-height: inherit"]) {
      expect(liveRule).toContain(decl);
    }
  });

  it("複製と textarea の折り返し規則を一致させ、ブロック種別ごとの間隔を持つ", () => {
    const css = readFileSync("src/composer/composer.css", "utf8");
    const shared = css.match(/\.nx-live-field::after,\s*\.nx-live-input\s*\{([^}]*)\}/)?.[1] ?? "";
    for (const decl of ["box-sizing: border-box", "padding: 0", "line-height: inherit", "white-space: pre-wrap", "overflow-wrap: anywhere"]) {
      expect(shared).toContain(decl);
    }
    const blocks = css.match(/\.nx-md-live-blocks\s*\{([^}]*)\}/)?.[1] ?? "";
    expect(blocks).toContain("gap: 2px");
    expect(blocks).toContain("min-height: 56px");
    expect(blocks).toContain("max-height: 40vh");
    expect(blocks).toContain("overflow-y: auto");
    expect(css).toMatch(/data-kind="heading"\]:not\(:first-child\)\s*\{\s*margin-top: 4px;/);
    expect(css).toMatch(/data-kind="code_fence"\]\s*\{\s*margin: 3px 0;\s*padding: 6px 8px;/);
  });
});

describe("PermissionModePicker", () => {
  it("Escape・Enter 選択後にトリガーへフォーカスを戻し、外部フォーカス移動で閉じる", () => {
    const onChange = vi.fn();
    render(
      <div>
        <PermissionModePicker value="approval_required" onChange={onChange} />
        <button type="button">outside</button>
      </div>,
    );
    const trigger = screen.getByRole("button", { name: /アクセス権/ });
    fireEvent.click(trigger);
    const listbox = screen.getByRole("listbox");
    expect(listbox).toBeTruthy();

    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(trigger);

    fireEvent.click(trigger);
    const options = screen.getAllByRole("option");
    fireEvent.keyDown(options[0], { key: "ArrowDown" });
    expect(document.activeElement).toBe(options[1]);
    fireEvent.keyDown(options[1], { key: "Enter" });
    expect(onChange).toHaveBeenCalledWith("auto_edit");
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(trigger);

    fireEvent.click(trigger);
    const outside = screen.getByRole("button", { name: "outside" });
    fireEvent.blur(trigger.parentElement!, { relatedTarget: outside });
    expect(screen.queryByRole("listbox")).toBeNull();
  });
});
