import {
  forwardRef,
  useImperativeHandle,
  useLayoutEffect,
  useReducer,
  useRef,
  type ChangeEvent,
  type ClipboardEvent,
  type CompositionEvent,
  type FocusEvent,
  type KeyboardEvent,
  type MouseEvent,
  type MutableRefObject,
  type Ref,
} from "react";
import { useTranslation } from "react-i18next";
import type { FsPreviewImageResult } from "@nexum/rpc-types";
import type { RichMessageViewProps } from "../rich-message/RichMessageView";
import {
  applyInputRule,
  blockStarts,
  codeFenceFromParagraph,
  continuationBlock,
  createLiveBlockId,
  globalOffsetToLocal,
  localOffsetToGlobal,
  parseLiveBlocks,
  reconcileLiveBlockIds,
  renumberOrderedFrom,
  serializeLiveBlocks,
  setTaskChecked,
  toParagraph,
  withContent,
  type LiveBlock,
} from "./liveMarkdownModel";
import {
  setComposerInputMode,
  usePromptSettings,
  type ComposerInputMode,
} from "./promptSettingsStore";
import "./composer.css";

/** 入力モード切替ピル `[ Markdown | Raw ]`。ヘッダや操作バーへ単体で配置できる。 */
export function ComposerInputModeToggle({
  mode,
  onModeChange,
  disabled = false,
  className,
}: {
  mode: ComposerInputMode;
  onModeChange: (mode: ComposerInputMode) => void;
  disabled?: boolean;
  className?: string;
}) {
  const { t } = useTranslation();
  const options: { value: ComposerInputMode; label: string }[] = [
    { value: "markdown_live", label: t("composer.modeMarkdown") },
    { value: "raw", label: t("composer.modeRaw") },
  ];
  return (
    <div
      className={className ? `nx-md-mode-toggle ${className}` : "nx-md-mode-toggle"}
      role="group"
      aria-label={t("composer.modeToggleLabel")}
    >
      {options.map((option) => (
        <button
          key={option.value}
          type="button"
          className={mode === option.value ? "nx-md-mode-btn is-active" : "nx-md-mode-btn"}
          aria-pressed={mode === option.value}
          disabled={disabled}
          onClick={() => onModeChange(option.value)}
        >
          {option.label}
        </button>
      ))}
    </div>
  );
}

/** 親から全文基準でカーソルを操作するためのハンドル。 */
export interface ComposerMarkdownEditorHandle {
  /** 編集状態へ入り、現在のカーソル位置の textarea へフォーカスする。 */
  focus(): void;
  /** 全文基準のオフセットで選択範囲を設定する（`value` 更新と同時に呼んでよい）。 */
  setSelection(start: number, end?: number): void;
  /** 全文基準の現在の選択範囲。 */
  getSelection(): { start: number; end: number };
}

/**
 * `onChange` / `onSelect` は全文基準の値・オフセットを受け取る。
 * `onKeyDown` は編集補助より先に呼ばれ、`preventDefault()` した場合は編集補助・ブロック移動を行わない。
 */
export interface ComposerMarkdownEditorProps {
  value: string;
  onChange: (value: string, cursor: number) => void;
  /** 未指定時は `promptSettingsStore.composerInputMode` に連動する。 */
  mode?: ComposerInputMode;
  /** 未指定時は `setComposerInputMode` で永続化する。 */
  onModeChange?: (mode: ComposerInputMode) => void;
  /** エディタ上部へモード切替ピルを表示する（ヘッダへ外出しする場合は `ComposerInputModeToggle` を使う）。 */
  showModeToggle?: boolean;
  /** 現在カーソルのある textarea を受け取る。 */
  textareaRef?: Ref<HTMLTextAreaElement>;
  onSelect?: (start: number, end: number) => void;
  onKeyDown?: (event: KeyboardEvent<HTMLTextAreaElement>) => void;
  onPaste?: (event: ClipboardEvent<HTMLTextAreaElement>) => void;
  /** エディタ外からフォーカスが入ったときだけ呼ばれる。 */
  onFocus?: (event: FocusEvent<HTMLTextAreaElement>) => void;
  /** エディタ外へフォーカスが移ったときだけ呼ばれる。 */
  onBlur?: (event: FocusEvent<HTMLTextAreaElement>) => void;
  placeholder?: string;
  disabled?: boolean;
  "aria-label"?: string;
  rows?: number;
  className?: string;
  /** 互換のため受け付ける（ライブ編集は textarea 上で装飾するため使用しない）。 */
  renderText?: RichMessageViewProps["renderText"];
  /** 互換のため受け付ける（ライブ編集は textarea 上で装飾するため使用しない）。 */
  previewImage?: (path: string) => Promise<FsPreviewImageResult>;
}

interface UndoEntry {
  before: LiveBlock[];
  beforeCaret: number;
  after: LiveBlock[];
  afterCaret: number;
}

const MAX_UNDO = 100;
const LIST_KINDS = new Set<LiveBlock["kind"]>(["blockquote", "bullet_item", "ordered_item", "task_item"]);

function assignRef<T>(ref: Ref<T> | undefined, value: T | null) {
  if (typeof ref === "function") ref(value);
  else if (ref) (ref as MutableRefObject<T | null>).current = value;
}

function replaceAt(blocks: LiveBlock[], index: number, ...items: LiveBlock[]): LiveBlock[] {
  return [...blocks.slice(0, index), ...items, ...blocks.slice(index + 1)];
}

function contentEnd(blocks: LiveBlock[], index: number): number {
  return blockStarts(blocks)[index] + blocks[index].prefix.length + blocks[index].content.length;
}

function contentStart(blocks: LiveBlock[], index: number): number {
  return blockStarts(blocks)[index] + blocks[index].prefix.length;
}

function BlockGutter({
  block,
  disabled,
  onToggleTask,
}: {
  block: LiveBlock;
  disabled: boolean;
  onToggleTask: () => void;
}) {
  switch (block.kind) {
    case "bullet_item":
      return (
        <span className="nx-live-gutter" aria-hidden="true">
          •
        </span>
      );
    case "ordered_item":
      return (
        <span className="nx-live-gutter" aria-hidden="true">
          {`${block.ordinal}${block.marker}`}
        </span>
      );
    case "task_item":
      return (
        <input
          type="checkbox"
          className="nx-live-check"
          checked={block.checked ?? false}
          disabled={disabled}
          onMouseDown={(e) => e.preventDefault()}
          onChange={onToggleTask}
        />
      );
    case "code_fence":
      return block.lang ? <span className="nx-live-lang">{block.lang}</span> : null;
    default:
      return null;
  }
}

/**
 * プロンプト入力欄。`raw` は単一 textarea、`markdown_live` は Markdown を行ブロックへ分解し、
 * 構文記号を隠した textarea 群でその場編集する。値は常に親が全文で保持するため、切替で内容は失われない。
 */
export const ComposerMarkdownEditor = forwardRef<ComposerMarkdownEditorHandle, ComposerMarkdownEditorProps>(
  function ComposerMarkdownEditor(
    {
      value,
      onChange,
      mode: modeProp,
      onModeChange,
      showModeToggle = false,
      textareaRef,
      onSelect,
      onKeyDown,
      onPaste,
      onFocus,
      onBlur,
      placeholder,
      disabled = false,
      "aria-label": ariaLabel,
      rows = 3,
      className,
    },
    ref,
  ) {
    const settings = usePromptSettings();
    const mode = modeProp ?? settings.composerInputMode;
    const changeMode = onModeChange ?? setComposerInputMode;
    const live = mode === "markdown_live";

    const [, forceRender] = useReducer((n: number) => n + 1, 0);
    const containerRef = useRef<HTMLDivElement>(null);
    const rawRef = useRef<HTMLTextAreaElement | null>(null);
    const textareas = useRef(new Map<string, HTMLTextAreaElement>());
    const blocksRef = useRef<LiveBlock[] | null>(null);
    const activeIdRef = useRef<string | null>(null);
    const selectionRef = useRef({ start: value.length, end: value.length });
    const pendingSelection = useRef<{ start: number; end: number } | null>(null);
    const composingRef = useRef(false);
    const compositionBase = useRef("");
    // IME 確定で構造変換した直後に届く、変換前の値のままの遅延 input（macOS WKWebView）を捨てるための記録。
    const staleInput = useRef<{ blockId: string; rawValue: string } | null>(null);
    const undoStack = useRef<UndoEntry[]>([]);
    const redoStack = useRef<UndoEntry[]>([]);

    // 親の値と行ブロックがずれたら（外部からの差し替え・モード切替）再分解し、一致する行の ID を引き継ぐ。
    if (live && (!blocksRef.current || serializeLiveBlocks(blocksRef.current) !== value)) {
      const parsed = parseLiveBlocks(value);
      blocksRef.current = blocksRef.current ? reconcileLiveBlockIds(blocksRef.current, parsed) : parsed;
    }
    const blocks = live ? blocksRef.current! : [];

    const requestSelection = (start: number, end = start) => {
      selectionRef.current = { start, end };
      pendingSelection.current = { start, end };
      forceRender();
    };

    useImperativeHandle(
      ref,
      () => ({
        focus() {
          requestSelection(selectionRef.current.start, selectionRef.current.end);
        },
        setSelection(start, end = start) {
          requestSelection(start, end);
        },
        getSelection() {
          return { ...selectionRef.current };
        },
      }),
      [],
    );

    // 親の値更新・ブロック変換後に、全文基準の選択範囲を該当 textarea のローカル位置へ反映する。
    useLayoutEffect(() => {
      const target = pendingSelection.current;
      if (!live) {
        assignRef(textareaRef, rawRef.current);
        const el = rawRef.current;
        if (!el || !target || el.value !== value) return;
        pendingSelection.current = null;
        if (document.activeElement !== el) el.focus();
        el.setSelectionRange(Math.min(target.start, value.length), Math.min(target.end, value.length));
        return;
      }
      const current = blocksRef.current!;
      const activeId = activeIdRef.current;
      assignRef(textareaRef, (activeId && textareas.current.get(activeId)) || textareas.current.get(current[0].id) || null);
      if (!target || composingRef.current || serializeLiveBlocks(current) !== value) return;
      const from = globalOffsetToLocal(current, target.start);
      const to = globalOffsetToLocal(current, target.end);
      const el = textareas.current.get(from.id);
      if (!el) return;
      pendingSelection.current = null;
      activeIdRef.current = from.id;
      assignRef(textareaRef, el);
      if (document.activeElement !== el) el.focus();
      el.setSelectionRange(from.offset, to.id === from.id ? to.offset : from.offset);
    });

    /** ブロック列を確定して親へ全文を通知する。`undoFrom` を渡すと構造変換として Undo 履歴へ積む。 */
    const commitBlocks = (
      next: LiveBlock[],
      caret: number,
      {
        undoFrom,
        beforeCaret = selectionRef.current.start,
        end = caret,
        focus = true,
      }: { undoFrom?: LiveBlock[]; beforeCaret?: number; end?: number; focus?: boolean } = {},
    ) => {
      if (undoFrom) {
        undoStack.current.push({ before: undoFrom, beforeCaret, after: next, afterCaret: caret });
        if (undoStack.current.length > MAX_UNDO) undoStack.current.shift();
        redoStack.current = [];
      }
      blocksRef.current = next;
      selectionRef.current = { start: caret, end };
      if (focus) pendingSelection.current = { start: caret, end };
      const text = serializeLiveBlocks(next);
      if (text !== value) onChange(text, caret);
      forceRender();
    };

    const handleRawChange = (event: ChangeEvent<HTMLTextAreaElement>) => {
      const { value: next, selectionStart } = event.target;
      selectionRef.current = { start: selectionStart, end: selectionStart };
      onChange(next, selectionStart);
    };

    const handleRawSelect = (el: HTMLTextAreaElement) => {
      selectionRef.current = { start: el.selectionStart, end: el.selectionEnd };
      onSelect?.(el.selectionStart, el.selectionEnd);
    };

    /** 複数行になった行だけを再分解する（全文は変わらないため位置も保たれる）。 */
    const splitLines = (current: LiveBlock[], index: number, typed: LiveBlock, caret: number) => {
      const parsed = parseLiveBlocks(typed.prefix + typed.content);
      parsed[0] = { ...parsed[0], id: typed.id };
      commitBlocks(replaceAt(current, index, ...parsed), caret, { undoFrom: current });
    };

    const handleBlockChange = (index: number, event: ChangeEvent<HTMLTextAreaElement>) => {
      const current = blocksRef.current!;
      const block = current[index];
      const content = event.target.value;
      const stale = staleInput.current;
      staleInput.current = null;
      if (stale?.blockId === block.id && stale.rawValue === content) return;
      const caret = contentStart(current, index) + event.target.selectionStart;
      const typed = withContent(block, content);
      // 複数行の貼り付け・段落内の改行（IME 変換中は確定時に扱う）。
      if (block.kind !== "code_fence" && !composingRef.current && content.includes("\n")) {
        splitLines(current, index, typed, caret);
        return;
      }
      const typedBlocks = replaceAt(current, index, typed);
      const converted = composingRef.current ? null : applyInputRule(typed, block.content);
      if (!converted) {
        commitBlocks(typedBlocks, caret, { focus: false });
        return;
      }
      const next = replaceAt(current, index, converted);
      commitBlocks(next, converted.kind === "code_fence" ? contentStart(next, index) : caret, {
        undoFrom: typedBlocks,
        beforeCaret: caret,
      });
    };

    const handleCompositionEnd = (index: number, event: CompositionEvent<HTMLTextAreaElement>) => {
      composingRef.current = false;
      const current = blocksRef.current!;
      const block = current[index];
      const rawValue = event.currentTarget.value;
      const typed = withContent(block, rawValue);
      const caret = contentStart(current, index) + event.currentTarget.selectionStart;
      if (block.kind !== "code_fence" && rawValue.includes("\n")) {
        staleInput.current = { blockId: block.id, rawValue };
        splitLines(current, index, typed, caret);
        return;
      }
      const converted = applyInputRule(typed, compositionBase.current);
      if (!converted) return;
      staleInput.current = { blockId: block.id, rawValue };
      const typedBlocks = replaceAt(current, index, typed);
      const next = replaceAt(current, index, converted);
      commitBlocks(next, converted.kind === "code_fence" ? contentStart(next, index) : caret, {
        undoFrom: typedBlocks,
        beforeCaret: caret,
      });
    };

    const handleUndo = (event: KeyboardEvent<HTMLTextAreaElement>) => {
      const redo = event.shiftKey;
      const from = redo ? redoStack.current : undoStack.current;
      const entry = from[from.length - 1];
      if (!entry || (redo ? entry.before : entry.after) !== blocksRef.current) {
        // 構造変換の後に通常入力があった場合は textarea 標準の Undo に任せる。
        undoStack.current = [];
        redoStack.current = [];
        return;
      }
      event.preventDefault();
      from.pop();
      (redo ? undoStack : redoStack).current.push(entry);
      if (redo) commitBlocks(entry.after, entry.afterCaret);
      else commitBlocks(entry.before, entry.beforeCaret);
    };

    const handleEnter = (index: number, event: KeyboardEvent<HTMLTextAreaElement>, start: number, end: number) => {
      const current = blocksRef.current!;
      const block = current[index];
      if (block.kind === "paragraph") {
        const fence = start === end && end === block.content.length ? codeFenceFromParagraph(block, "enter") : null;
        if (!fence) return;
        event.preventDefault();
        const next = replaceAt(current, index, fence);
        commitBlocks(next, contentStart(next, index), { undoFrom: current });
        return;
      }
      // 見出し・コードは textarea 標準の改行に任せ、変更時の再分解で次行を段落にする。
      if (!LIST_KINDS.has(block.kind)) return;
      event.preventDefault();
      if (block.content === "") {
        commitBlocks(replaceAt(current, index, toParagraph(block)), blockStarts(current)[index], { undoFrom: current });
        return;
      }
      const follow = continuationBlock(block, block.content.slice(end))!;
      let next = replaceAt(current, index, withContent(block, block.content.slice(0, start)), follow);
      if (block.kind === "ordered_item") next = renumberOrderedFrom(next, index + 2);
      commitBlocks(next, contentStart(next, index + 1), { undoFrom: current });
    };

    const handleBackspaceAtStart = (index: number, event: KeyboardEvent<HTMLTextAreaElement>) => {
      const current = blocksRef.current!;
      const block = current[index];
      if (block.kind === "code_fence") {
        event.preventDefault();
        const parsed = parseLiveBlocks(block.content);
        parsed[0] = { ...parsed[0], id: block.id };
        commitBlocks(replaceAt(current, index, ...parsed), blockStarts(current)[index], { undoFrom: current });
        return;
      }
      if (block.kind !== "paragraph") {
        event.preventDefault();
        commitBlocks(replaceAt(current, index, toParagraph(block)), blockStarts(current)[index], { undoFrom: current });
        return;
      }
      if (index === 0) return;
      event.preventDefault();
      const prev = current[index - 1];
      const caret = contentEnd(current, index - 1);
      if (prev.kind === "code_fence") {
        if (block.content === "") commitBlocks(current.filter((_, i) => i !== index), caret, { undoFrom: current });
        else requestSelection(caret);
        return;
      }
      const merged = withContent(prev, prev.content + block.content);
      commitBlocks([...current.slice(0, index - 1), merged, ...current.slice(index + 1)], caret, { undoFrom: current });
    };

    const handleBlockKeyDown = (index: number, event: KeyboardEvent<HTMLTextAreaElement>) => {
      onKeyDown?.(event);
      if (event.defaultPrevented) return;
      if (composingRef.current || event.nativeEvent.isComposing || event.keyCode === 229) return;
      const current = blocksRef.current!;
      const block = current[index];
      const el = event.currentTarget;
      const start = el.selectionStart;
      const end = el.selectionEnd;
      const mod = event.ctrlKey || event.metaKey;
      const key = event.key.toLowerCase();

      if (mod && !event.altKey && key === "z") {
        handleUndo(event);
        return;
      }
      if (mod && !event.altKey && (key === "b" || event.key === "`")) {
        event.preventDefault();
        const mark = key === "b" ? "**" : "`";
        const content = block.content;
        const wrapped = content.slice(0, start) + mark + content.slice(start, end) + mark + content.slice(end);
        const base = contentStart(current, index);
        commitBlocks(replaceAt(current, index, withContent(block, wrapped)), base + start + mark.length, {
          undoFrom: current,
          end: base + end + mark.length,
        });
        return;
      }
      if (event.key === "Enter" && !mod && !event.altKey) {
        handleEnter(index, event, start, end);
        return;
      }
      if (start !== end || event.shiftKey || mod || event.altKey) return;
      if (event.key === "Backspace" && start === 0) {
        handleBackspaceAtStart(index, event);
      } else if (
        event.key === "Delete" &&
        start === block.content.length &&
        index < current.length - 1 &&
        block.kind !== "code_fence" &&
        current[index + 1].kind !== "code_fence"
      ) {
        event.preventDefault();
        const merged = withContent(block, block.content + current[index + 1].content);
        commitBlocks(replaceAt(current, index, merged).filter((_, i) => i !== index + 1), contentStart(current, index) + start, {
          undoFrom: current,
        });
      } else if (event.key === "ArrowUp" && index > 0 && !block.content.slice(0, start).includes("\n")) {
        event.preventDefault();
        requestSelection(contentEnd(current, index - 1));
      } else if (event.key === "ArrowDown" && !block.content.slice(start).includes("\n")) {
        if (index < current.length - 1) {
          event.preventDefault();
          requestSelection(contentStart(current, index + 1));
        } else if (block.kind === "code_fence") {
          // 末尾のコードブロックから抜けるための空段落を追加する。
          event.preventDefault();
          const next = [...current, { id: createLiveBlockId(), kind: "paragraph" as const, prefix: "", content: "", suffix: "" }];
          commitBlocks(next, serializeLiveBlocks(next).length);
        }
      }
    };

    const handleBlockSelect = (blockId: string, el: HTMLTextAreaElement) => {
      // React は keydown でも onSelect を発火するため、ブロック移動などの反映待ちの間は古い位置で上書きしない。
      if (pendingSelection.current) return;
      const current = blocksRef.current!;
      const start = localOffsetToGlobal(current, blockId, el.selectionStart);
      const end = localOffsetToGlobal(current, blockId, el.selectionEnd);
      selectionRef.current = { start, end };
      onSelect?.(start, end);
    };

    const toggleTask = (index: number) => {
      const current = blocksRef.current!;
      const block = current[index];
      commitBlocks(replaceAt(current, index, setTaskChecked(block, !block.checked)), selectionRef.current.start, {
        undoFrom: current,
        end: selectionRef.current.end,
        focus: false,
      });
    };

    const isInside = (node: EventTarget | null) => node instanceof Node && !!containerRef.current?.contains(node);

    const handleBlockFocus = (blockId: string, event: FocusEvent<HTMLTextAreaElement>) => {
      activeIdRef.current = blockId;
      assignRef(textareaRef, event.currentTarget);
      if (!isInside(event.relatedTarget)) onFocus?.(event);
    };

    const handleBlur = (event: FocusEvent<HTMLTextAreaElement>) => {
      if (!isInside(event.relatedTarget)) onBlur?.(event);
    };

    // ブロック外の余白クリックは末尾へカーソルを置く。
    const handleSurfaceMouseDown = (event: MouseEvent<HTMLDivElement>) => {
      if (disabled || event.target !== event.currentTarget) return;
      event.preventDefault();
      requestSelection(value.length);
    };

    const renderBlock = (block: LiveBlock, index: number) => (
      <div
        key={block.id}
        className="nx-live-block"
        data-kind={block.kind}
        data-level={block.level}
        data-checked={block.kind === "task_item" ? String(block.checked) : undefined}
        style={block.indent ? { marginLeft: `${block.indent.replace(/\t/g, "  ").length}ch` } : undefined}
      >
        <BlockGutter block={block} disabled={disabled} onToggleTask={() => toggleTask(index)} />
        <div className="nx-live-field" data-value={`${block.content} `}>
          <textarea
            ref={(el) => {
              if (el) textareas.current.set(block.id, el);
              else textareas.current.delete(block.id);
            }}
            className="nx-live-input"
            rows={1}
            value={block.content}
            placeholder={value === "" ? placeholder : undefined}
            disabled={disabled}
            aria-label={ariaLabel && index > 0 ? `${ariaLabel} ${index + 1}` : ariaLabel}
            spellCheck={block.kind !== "code_fence"}
            onChange={(e) => handleBlockChange(index, e)}
            onSelect={(e) => handleBlockSelect(block.id, e.currentTarget)}
            onKeyDown={(e) => handleBlockKeyDown(index, e)}
            onPaste={onPaste}
            onFocus={(e) => handleBlockFocus(block.id, e)}
            onBlur={handleBlur}
            onCompositionStart={(e) => {
              composingRef.current = true;
              compositionBase.current = e.currentTarget.value;
            }}
            onCompositionEnd={(e) => handleCompositionEnd(index, e)}
          />
        </div>
      </div>
    );

    return (
      <div
        ref={containerRef}
        className={className ? `nx-md-editor ${className}` : "nx-md-editor"}
        data-composer-input-mode={mode}
      >
        {showModeToggle && <ComposerInputModeToggle mode={mode} onModeChange={changeMode} disabled={disabled} />}
        {live ? (
          <div
            className="nx-md-live-blocks"
            style={{ minHeight: `${rows * 1.5}em` }}
            onMouseDown={handleSurfaceMouseDown}
          >
            {blocks.map(renderBlock)}
          </div>
        ) : (
          <textarea
            ref={rawRef}
            className="nx-md-raw-input"
            value={value}
            rows={rows}
            placeholder={placeholder}
            disabled={disabled}
            aria-label={ariaLabel}
            onChange={handleRawChange}
            onSelect={(e) => handleRawSelect(e.currentTarget)}
            onKeyDown={onKeyDown}
            onPaste={onPaste}
            onFocus={onFocus}
            onBlur={onBlur}
          />
        )}
      </div>
    );
  },
);
