import {
  forwardRef,
  useCallback,
  useImperativeHandle,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ClipboardEvent,
  type FocusEvent,
  type KeyboardEvent,
  type MutableRefObject,
  type Ref,
} from "react";
import { useTranslation } from "react-i18next";
import type { FsPreviewImageResult } from "@nexum/rpc-types";
import { RichMessageView, type RichMessageViewProps } from "../rich-message/RichMessageView";
import {
  setComposerInputMode,
  usePromptSettings,
  type ComposerInputMode,
} from "./promptSettingsStore";
import "./composer.css";

/** 編集単位となる Markdown ブロック。`raw` は区切りの空行まで含む元テキストの部分文字列。 */
export interface EditableMarkdownBlock {
  id: string;
  raw: string;
  startOffset: number;
  endOffset: number;
}

const FENCE_OPEN = /^ {0,3}(`{3,}|~{3,})/;

/**
 * テキストを空行区切りの編集ブロックへ分割する。フェンスドコードブロック内の空行では分割しない。
 * 区切りの空行は直前ブロックの末尾に、先頭の空行は最初のブロックに含めるため、
 * `blocks.map((b) => b.raw).join("") === text` が常に成り立つ。
 */
export function splitEditableMarkdownBlocks(text: string): EditableMarkdownBlock[] {
  const blocks: EditableMarkdownBlock[] = [];
  const lines = text.match(/[^\n]*\n|[^\n]+$/g) ?? [];
  let start = 0;
  let offset = 0;
  let hasContent = false;
  let sawBlank = false;
  let fence: { char: string; length: number } | null = null;

  for (const line of lines) {
    const content = line.replace(/\r?\n$/, "");
    const blank = fence === null && content.trim() === "";
    if (fence === null && !blank && sawBlank && hasContent) {
      blocks.push({ id: `b${blocks.length}`, raw: text.slice(start, offset), startOffset: start, endOffset: offset });
      start = offset;
    }
    if (fence) {
      const close = new RegExp(`^ {0,3}${fence.char === "`" ? "`" : "~"}{${fence.length},}\\s*$`);
      if (close.test(content)) fence = null;
    } else {
      const open = FENCE_OPEN.exec(content);
      if (open) fence = { char: open[1][0], length: open[1].length };
    }
    if (!blank) hasContent = true;
    sawBlank = blank;
    offset += line.length;
  }
  if (offset > start) {
    blocks.push({ id: `b${blocks.length}`, raw: text.slice(start, offset), startOffset: start, endOffset: offset });
  }
  return blocks;
}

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
  textareaRef?: Ref<HTMLTextAreaElement>;
  onSelect?: (start: number, end: number) => void;
  onKeyDown?: (event: KeyboardEvent<HTMLTextAreaElement>) => void;
  onPaste?: (event: ClipboardEvent<HTMLTextAreaElement>) => void;
  onFocus?: (event: FocusEvent<HTMLTextAreaElement>) => void;
  /** エディタ外へフォーカスが移ったときだけ呼ばれる。 */
  onBlur?: (event: FocusEvent<HTMLTextAreaElement>) => void;
  placeholder?: string;
  disabled?: boolean;
  "aria-label"?: string;
  rows?: number;
  className?: string;
  renderText?: RichMessageViewProps["renderText"];
  previewImage?: (path: string) => Promise<FsPreviewImageResult>;
}

interface UndoEntry {
  before: string;
  beforeCaret: number;
  after: string;
  afterCaret: number;
}

const LIST_MARKER = /^(\s*)([-*+]|(\d+)([.)]))(\s+)(\[[ xX]\]\s+)?/;

function assignRef<T>(ref: Ref<T> | undefined, value: T | null) {
  if (typeof ref === "function") ref(value);
  else if (ref) (ref as MutableRefObject<T | null>).current = value;
}

function contentEnd(block: EditableMarkdownBlock): number {
  return block.startOffset + block.raw.replace(/\s+$/, "").length;
}

function resolveActiveIndex(blocks: EditableMarkdownBlock[], anchor: number, caret: number): number {
  const anchored = blocks.findIndex((b) => b.startOffset === anchor);
  if (anchored >= 0 && caret >= blocks[anchored].startOffset && caret <= blocks[anchored].endOffset) {
    return anchored;
  }
  const containing = blocks.findIndex((b) => caret >= b.startOffset && caret < b.endOffset);
  return containing >= 0 ? containing : blocks.length - 1;
}

/** 改行入力時のリスト継続。空のマーカー行ではマーカーを外す。対象外なら `null`。 */
function continueList(value: string, caret: number): { value: string; caret: number } | null {
  const lineStart = value.lastIndexOf("\n", caret - 1) + 1;
  const lineEndIndex = value.indexOf("\n", caret);
  const lineEnd = lineEndIndex < 0 ? value.length : lineEndIndex;
  const match = LIST_MARKER.exec(value.slice(lineStart, lineEnd));
  if (!match || caret < lineStart + match[0].length) return null;
  if (value.slice(lineStart + match[0].length, lineEnd).trim() === "") {
    return { value: value.slice(0, lineStart) + value.slice(lineEnd), caret: lineStart };
  }
  const [, indent, bullet, num, delim, space, task] = match;
  const marker = num ? `${Number(num) + 1}${delim}` : bullet;
  const insert = `\n${indent}${marker}${space}${task ? "[ ] " : ""}`;
  return { value: value.slice(0, caret) + insert + value.slice(caret), caret: caret + insert.length };
}

/**
 * プロンプト入力欄。`raw` は単一 textarea、`markdown_live` は編集中の 1 ブロックだけを textarea とし、
 * 他のブロックを `RichMessageView` で整形表示する。値は常に親が全文で保持するため、切替で内容は失われない。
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
      renderText,
      previewImage,
    },
    ref,
  ) {
    const settings = usePromptSettings();
    const mode = modeProp ?? settings.composerInputMode;
    const changeMode = onModeChange ?? setComposerInputMode;
    const live = mode === "markdown_live";

    const containerRef = useRef<HTMLDivElement>(null);
    const inputRef = useRef<HTMLTextAreaElement | null>(null);
    const composingRef = useRef(false);
    const pendingSelection = useRef<{ start: number; end: number } | null>(null);
    const undoStack = useRef<UndoEntry[]>([]);
    const redoStack = useRef<UndoEntry[]>([]);
    const [editing, setEditing] = useState(false);
    const [selection, setSelectionState] = useState({ start: value.length, end: value.length, anchor: 0 });

    const blocks = useMemo(() => {
      const split = live ? splitEditableMarkdownBlocks(value) : [];
      return split.length > 0 ? split : [{ id: "b0", raw: value, startOffset: 0, endOffset: value.length }];
    }, [live, value]);

    const showInput = !live || editing || value.trim() === "";
    const caret = Math.min(selection.start, value.length);
    const activeIndex = live ? resolveActiveIndex(blocks, selection.anchor, caret) : 0;
    const active = blocks[activeIndex];

    const bindInput = useCallback(
      (node: HTMLTextAreaElement | null) => {
        inputRef.current = node;
        assignRef(textareaRef, node);
      },
      [textareaRef],
    );

    const select = useCallback((start: number, end = start, anchor?: number) => {
      pendingSelection.current = { start, end };
      setSelectionState((prev) => ({ start, end, anchor: anchor ?? prev.anchor }));
    }, []);

    useImperativeHandle(
      ref,
      () => ({
        focus() {
          setEditing(true);
          select(selection.start, selection.end);
        },
        setSelection(start, end = start) {
          setEditing(true);
          select(start, end);
        },
        getSelection() {
          return { start: selection.start, end: selection.end };
        },
      }),
      [select, selection.end, selection.start],
    );

    // 親の値更新・ブロック移動後に、全文基準の選択範囲を編集中 textarea のローカル位置へ反映する。
    useLayoutEffect(() => {
      const el = inputRef.current;
      const target = pendingSelection.current;
      if (!el || !target || composingRef.current) return;
      if (el.value !== active.raw) return;
      pendingSelection.current = null;
      if (document.activeElement !== el) el.focus();
      const clamp = (n: number) => Math.max(0, Math.min(active.raw.length, n - active.startOffset));
      el.setSelectionRange(clamp(target.start), clamp(target.end));
    });

    const commit = (next: string, start: number, end = start) => {
      select(start, end);
      onChange(next, start);
    };

    const applyTransform = (next: string, nextCaret: number, nextEnd = nextCaret) => {
      undoStack.current.push({ before: value, beforeCaret: caret, after: next, afterCaret: nextCaret });
      redoStack.current = [];
      commit(next, nextCaret, nextEnd);
    };

    const wrapSelection = (start: number, end: number, mark: string) => {
      const inner = value.slice(start, end);
      applyTransform(
        value.slice(0, start) + mark + inner + mark + value.slice(end),
        start + mark.length,
        end + mark.length,
      );
    };

    const activate = (index: number, at: number) => {
      setEditing(true);
      select(at, at, blocks[index].startOffset);
    };

    const handleKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
      onKeyDown?.(event);
      if (event.defaultPrevented || !live) return;
      if (composingRef.current || event.nativeEvent.isComposing || event.keyCode === 229) return;
      const el = event.currentTarget;
      const start = active.startOffset + el.selectionStart;
      const end = active.startOffset + el.selectionEnd;
      const mod = event.ctrlKey || event.metaKey;
      const key = event.key.toLowerCase();

      if (mod && !event.altKey && key === "z") {
        const from = event.shiftKey ? redoStack.current : undoStack.current;
        const entry = from[from.length - 1];
        const current = event.shiftKey ? entry?.before : entry?.after;
        if (!entry || current !== value) {
          undoStack.current = [];
          redoStack.current = [];
          return;
        }
        event.preventDefault();
        from.pop();
        (event.shiftKey ? undoStack : redoStack).current.push(entry);
        if (event.shiftKey) commit(entry.after, entry.afterCaret);
        else commit(entry.before, entry.beforeCaret);
        return;
      }
      if (mod && !event.altKey && (key === "b" || event.key === "`")) {
        event.preventDefault();
        wrapSelection(start, end, key === "b" ? "**" : "`");
        return;
      }
      if (event.key === "Enter" && !mod && !event.altKey && start === end) {
        if (/^\s*(`{3,}|~{3,})/.test(active.raw)) return;
        const next = continueList(value, start);
        if (next) {
          event.preventDefault();
          applyTransform(next.value, next.caret);
        }
        return;
      }
      if (start !== end || event.shiftKey || mod || event.altKey) return;
      const local = el.selectionStart;
      if (event.key === "ArrowUp" && activeIndex > 0 && !active.raw.slice(0, local).includes("\n")) {
        event.preventDefault();
        activate(activeIndex - 1, contentEnd(blocks[activeIndex - 1]));
      } else if (
        event.key === "ArrowDown" &&
        activeIndex < blocks.length - 1 &&
        !active.raw.slice(local).replace(/\s+$/, "").includes("\n")
      ) {
        event.preventDefault();
        activate(activeIndex + 1, blocks[activeIndex + 1].startOffset);
      } else if (event.key === "Backspace" && local === 0 && activeIndex > 0) {
        event.preventDefault();
        commit(value.slice(0, start - 1) + value.slice(start), start - 1);
      }
    };

    const handleChange = (next: string, localStart: number) => {
      const full = value.slice(0, active.startOffset) + next + value.slice(active.endOffset);
      const cursor = active.startOffset + localStart;
      if (live) {
        // ブロックの分割・移動で textarea の内容が入力値と変わる場合だけ、描画後にカーソルを復元する。
        const nextBlocks = splitEditableMarkdownBlocks(full);
        const nextActive = nextBlocks[resolveActiveIndex(nextBlocks, active.startOffset, cursor)];
        if (nextActive && nextActive.raw !== next) pendingSelection.current = { start: cursor, end: cursor };
      }
      setSelectionState({ start: cursor, end: cursor, anchor: active.startOffset });
      onChange(full, cursor);
    };

    const handleSelect = (el: HTMLTextAreaElement) => {
      // React は keydown でも onSelect を発火するため、ブロック移動などの反映待ちの間は古い位置で上書きしない。
      if (pendingSelection.current) return;
      const start = active.startOffset + el.selectionStart;
      const end = active.startOffset + el.selectionEnd;
      setSelectionState({ start, end, anchor: active.startOffset });
      onSelect?.(start, end);
    };

    const handleBlur = (event: FocusEvent<HTMLTextAreaElement>) => {
      const next = event.relatedTarget as Node | null;
      if (next && containerRef.current?.contains(next)) return;
      setEditing(false);
      onBlur?.(event);
    };

    const input = (
      <textarea
        ref={bindInput}
        className={live ? "nx-md-live-input" : "nx-md-raw-input"}
        value={active.raw}
        rows={live && value.trim() !== "" ? Math.max(1, active.raw.replace(/\n+$/, "").split("\n").length) : rows}
        placeholder={placeholder}
        disabled={disabled}
        aria-label={ariaLabel}
        onChange={(e) => handleChange(e.target.value, e.target.selectionStart)}
        onSelect={(e) => handleSelect(e.currentTarget)}
        onKeyDown={handleKeyDown}
        onPaste={onPaste}
        onFocus={(e) => {
          setEditing(true);
          onFocus?.(e);
        }}
        onBlur={handleBlur}
        onCompositionStart={() => {
          composingRef.current = true;
        }}
        onCompositionEnd={() => {
          composingRef.current = false;
        }}
      />
    );

    const renderBlock = (block: EditableMarkdownBlock, index: number) => {
      if (block.raw.trim() === "") return null;
      return (
        <div
          key={block.id}
          className="nx-md-live-block"
          data-block-index={index}
          tabIndex={disabled ? -1 : 0}
          onClick={() => {
            if (!disabled) activate(index, contentEnd(block));
          }}
          onKeyDown={(e) => {
            if (!disabled && e.target === e.currentTarget && (e.key === "Enter" || e.key === " ")) {
              e.preventDefault();
              activate(index, contentEnd(block));
            }
          }}
        >
          <RichMessageView
            text={block.raw}
            defaultMode="preview"
            className="nx-md-live-rendered"
            renderText={renderText}
            previewImage={previewImage}
          />
        </div>
      );
    };

    return (
      <div
        ref={containerRef}
        className={className ? `nx-md-editor ${className}` : "nx-md-editor"}
        data-composer-input-mode={mode}
        data-editing={showInput ? "true" : "false"}
      >
        {showModeToggle && <ComposerInputModeToggle mode={mode} onModeChange={changeMode} disabled={disabled} />}
        {!live ? (
          input
        ) : (
          <div className="nx-md-live-blocks">
            {/* 編集中 textarea を常に同じ位置へ置き、ブロック移動で DOM が並べ替わってフォーカスを失わないようにする。 */}
            <div className="nx-md-live-group">
              {(showInput ? blocks.slice(0, activeIndex) : blocks).map((block, index) => renderBlock(block, index))}
            </div>
            {showInput && input}
            <div className="nx-md-live-group">
              {showInput && blocks.slice(activeIndex + 1).map((block, index) => renderBlock(block, activeIndex + 1 + index))}
            </div>
          </div>
        )}
      </div>
    );
  },
);
