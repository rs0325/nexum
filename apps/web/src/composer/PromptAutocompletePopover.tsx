import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import type { WorkspaceFileCandidate, WorkspaceSkillItem } from "@nexum/rpc-types";
import { Icon } from "../components/icons";
import { classifyFileKind } from "../file-viewer/fileKind";
import "./composer.css";

export type AutocompleteTriggerKind = "file" | "skill" | "command";

export interface AutocompleteTrigger {
  kind: AutocompleteTriggerKind;
  query: string;
  startIndex: number;
  endIndex: number;
}

export interface SlashCommandItem {
  command: string;
  description: string;
}

export const BUILTIN_SLASH_COMMANDS: SlashCommandItem[] = [
  { command: "/plan", description: "実装前に手順と設計計画を整理する" },
  { command: "/review", description: "変更差分をレビューし指摘事項をまとめる" },
  { command: "/diff", description: "現在のワークスペース差分を確認する" },
  { command: "/model", description: "使用モデル・推論レベルを切り替える" },
  { command: "/new", description: "新しい会話セッションを開始する" },
  { command: "/compact", description: "会話コンテキストを要約・圧縮する" },
  { command: "/help", description: "利用可能なコマンド一覧とヘルプを表示する" },
];

export interface AutocompleteCandidate {
  id: string;
  kind: AutocompleteTriggerKind;
  label: string;
  description?: string;
  insertText: string;
  isDir?: boolean;
}

/**
 * テキストエリア内のカーソル直前から `@` (ファイル) / `$` (スキル) / 行頭 `/` (コマンド)
 * の補完トリガを検出する。
 */
export function detectAutocompleteTrigger(
  text: string,
  cursorPos: number,
): AutocompleteTrigger | null {
  const safeCursor = Math.max(0, Math.min(cursorPos, text.length));
  const beforeCursor = text.slice(0, safeCursor);

  // 行頭 `/` コマンド補完（`/usr/local/bin` 等のパス誤爆を防ぐため `/` を含まないトークンのみ対象）
  const lineStart = beforeCursor.lastIndexOf("\n") + 1;
  const currentLineBeforeCursor = beforeCursor.slice(lineStart);
  const slashMatch = /^\/([^/\s]*)$/.exec(currentLineBeforeCursor);
  if (slashMatch) {
    return {
      kind: "command",
      query: slashMatch[1],
      startIndex: lineStart,
      endIndex: safeCursor,
    };
  }

  // 空白直後または先頭の `@query` / `$query`
  const tokenMatch = /(^|[\s(])([@$])([^\s]*)$/.exec(beforeCursor);
  if (tokenMatch) {
    const prefixLength = tokenMatch[1].length;
    const symbol = tokenMatch[2];
    const query = tokenMatch[3];
    // `$100` のような金額・数値表記でスキル補完が誤発火しないよう、非空時は識別子形式に限定する。
    if (symbol === "$" && query.length > 0 && !/^[A-Za-z_][A-Za-z0-9._-]*$/.test(query)) {
      return null;
    }
    const startIndex = beforeCursor.length - query.length - 1;
    if (startIndex >= prefixLength - 1) {
      return {
        kind: symbol === "@" ? "file" : "skill",
        query,
        startIndex,
        endIndex: safeCursor,
      };
    }
  }

  return null;
}

/** 選択された補完候補を元のテキストのトリガ区間へ差し込む。 */
export function applyAutocompleteSelection(
  text: string,
  trigger: AutocompleteTrigger,
  insertText: string,
): { nextText: string; nextCursor: number } {
  const before = text.slice(0, trigger.startIndex);
  const after = text.slice(trigger.endIndex);
  const suffix = after.startsWith(" ") || insertText.endsWith(" ") ? "" : " ";
  const nextText = `${before}${insertText}${suffix}${after}`;
  const nextCursor = before.length + insertText.length + suffix.length;
  return { nextText, nextCursor };
}

export interface PromptAutocompleteHandle {
  handleKeyDown: (event: KeyboardEvent<HTMLElement>) => boolean;
  isOpen: boolean;
}

export interface PromptAutocompletePopoverProps {
  text: string;
  cursorPos: number;
  onSearchFiles?: (query: string) => Promise<WorkspaceFileCandidate[]>;
  onListSkills?: (query: string) => Promise<WorkspaceSkillItem[]>;
  onInsertText: (nextText: string, nextCursor: number) => void;
  onExecuteCommand?: (command: string) => void;
  onDismiss?: () => void;
  slashCommands?: SlashCommandItem[];
}

/** `@` ファイル / `$` スキル / `/` スラッシュコマンドの入力補完ポップオーバー。 */
export const PromptAutocompletePopover = forwardRef<
  PromptAutocompleteHandle,
  PromptAutocompletePopoverProps
>(function PromptAutocompletePopover(
  {
    text,
    cursorPos,
    onSearchFiles,
    onListSkills,
    onInsertText,
    onExecuteCommand,
    onDismiss,
    slashCommands = BUILTIN_SLASH_COMMANDS,
  },
  ref,
) {
  const trigger = useMemo(() => detectAutocompleteTrigger(text, cursorPos), [text, cursorPos]);
  const [dismissedKey, setDismissedKey] = useState<string | null>(null);
  const [asyncCandidates, setAsyncCandidates] = useState<AutocompleteCandidate[]>([]);
  const [loading, setLoading] = useState(false);
  // 候補集合が変わった直後の受動 effect 競合を避けるため、選択位置はトリガ＋候補数スコープに紐付けて管理する。
  const [selection, setSelection] = useState<{ scope: string; index: number }>({ scope: "", index: 0 });

  const triggerKind = trigger?.kind ?? null;
  const triggerQuery = trigger?.query ?? "";
  const triggerKey = trigger ? `${trigger.kind}:${trigger.startIndex}:${trigger.query}` : null;
  const isDismissed = triggerKey !== null && dismissedKey === triggerKey;
  const activeTriggerKeyRef = useRef<string | null>(triggerKey);
  activeTriggerKeyRef.current = triggerKey;

  useEffect(() => {
    const currentKey = activeTriggerKeyRef.current;
    if (!triggerKind) {
      setDismissedKey(null);
      setAsyncCandidates([]);
      setLoading(false);
      return;
    }
    if (triggerKind === "command") {
      setAsyncCandidates([]);
      setLoading(false);
      return;
    }

    let cancelled = false;
    setAsyncCandidates([]);
    setLoading(true);

    if (triggerKind === "file" && onSearchFiles) {
      void onSearchFiles(triggerQuery)
        .then((files) => {
          if (cancelled || activeTriggerKeyRef.current !== currentKey) return;
          setAsyncCandidates(
            files.map((file) => ({
              id: `file:${file.relative_path}`,
              kind: "file",
              label: file.relative_path,
              description: file.is_dir ? "ディレクトリ" : "ファイル",
              insertText: `@${file.relative_path}`,
              isDir: file.is_dir,
            })),
          );
          setLoading(false);
        })
        .catch(() => {
          if (cancelled || activeTriggerKeyRef.current !== currentKey) return;
          setAsyncCandidates([]);
          setLoading(false);
        });
    } else if (triggerKind === "skill" && onListSkills) {
      void onListSkills(triggerQuery)
        .then((skills) => {
          if (cancelled || activeTriggerKeyRef.current !== currentKey) return;
          setAsyncCandidates(
            skills.map((skill) => ({
              id: `skill:${skill.name}`,
              kind: "skill",
              label: `$${skill.name}`,
              description: skill.description || skill.source,
              insertText: `$${skill.name}`,
            })),
          );
          setLoading(false);
        })
        .catch(() => {
          if (cancelled || activeTriggerKeyRef.current !== currentKey) return;
          setAsyncCandidates([]);
          setLoading(false);
        });
    } else {
      setAsyncCandidates([]);
      setLoading(false);
    }

    return () => {
      cancelled = true;
    };
  }, [triggerKind, triggerQuery, triggerKey, onSearchFiles, onListSkills]);

  const candidates = useMemo<AutocompleteCandidate[]>(() => {
    if (!trigger || isDismissed) return [];
    if (trigger.kind === "command") {
      const q = trigger.query.toLowerCase();
      return slashCommands
        .filter(
          (item) =>
            item.command.slice(1).toLowerCase().includes(q) ||
            item.description.toLowerCase().includes(q),
        )
        .map((item) => ({
          id: `cmd:${item.command}`,
          kind: "command",
          label: item.command,
          description: item.description,
          insertText: item.command,
        }));
    }
    return asyncCandidates;
  }, [trigger, isDismissed, slashCommands, asyncCandidates]);

  const selectionScope = `${triggerKey ?? ""}:${candidates.length}`;
  const activeIndex = selection.scope === selectionScope && selection.index < candidates.length ? selection.index : 0;

  const selectCandidate = useCallback(
    (candidate: AutocompleteCandidate) => {
      if (!trigger) return;
      if (candidate.kind === "command" && onExecuteCommand) {
        onExecuteCommand(candidate.insertText);
        setDismissedKey(triggerKey);
        return;
      }
      const { nextText, nextCursor } = applyAutocompleteSelection(
        text,
        trigger,
        candidate.insertText,
      );
      onInsertText(nextText, nextCursor);
    },
    [trigger, triggerKey, text, onInsertText, onExecuteCommand],
  );

  const isOpen = trigger !== null && !isDismissed && (loading || candidates.length > 0);

  useImperativeHandle(
    ref,
    () => ({
      isOpen,
      handleKeyDown: (event: KeyboardEvent<HTMLElement>) => {
        if (event.nativeEvent?.isComposing || event.keyCode === 229) {
          return false;
        }
        if (!isOpen) return false;
        if (event.key === "ArrowDown") {
          event.preventDefault();
          if (candidates.length > 0) {
            setSelection((prev) => ({
              scope: selectionScope,
              index: ((prev.scope === selectionScope ? prev.index : 0) + 1) % candidates.length,
            }));
          }
          return true;
        }
        if (event.key === "ArrowUp") {
          event.preventDefault();
          if (candidates.length > 0) {
            setSelection((prev) => ({
              scope: selectionScope,
              index: ((prev.scope === selectionScope ? prev.index : 0) - 1 + candidates.length) % candidates.length,
            }));
          }
          return true;
        }
        if (event.key === "Enter" || event.key === "Tab") {
          const chosen = candidates[activeIndex];
          if (chosen) {
            event.preventDefault();
            selectCandidate(chosen);
            return true;
          }
          return false;
        }
        if (event.key === "Escape") {
          event.preventDefault();
          setDismissedKey(triggerKey);
          onDismiss?.();
          return true;
        }
        return false;
      },
    }),
    [isOpen, candidates, activeIndex, selectionScope, selectCandidate, triggerKey, onDismiss],
  );

  if (!isOpen || !trigger) {
    return null;
  }

  return (
    <div
      className="nx-autocomplete-popover"
      data-autocomplete-kind={trigger.kind}
      role="listbox"
      aria-label={
        trigger.kind === "file"
          ? "ファイル候補"
          : trigger.kind === "skill"
            ? "スキル候補"
            : "コマンド候補"
      }
    >
      {loading && candidates.length === 0 ? (
        <div className="nx-autocomplete-loading muted">検索中…</div>
      ) : (
        candidates.map((item, idx) => {
          const isActive = idx === activeIndex;
          return (
            <button
              key={item.id}
              type="button"
              role="option"
              aria-selected={isActive}
              className={isActive ? "nx-autocomplete-item is-active" : "nx-autocomplete-item"}
              onMouseEnter={() => setSelection({ scope: selectionScope, index: idx })}
              onMouseDown={(event) => {
                // テキストエリアからフォーカスを奪わずに選択確定する。
                event.preventDefault();
                selectCandidate(item);
              }}
            >
              <Icon
                name={
                  item.kind === "file"
                    ? item.isDir
                      ? "folder"
                      : "file"
                    : item.kind === "skill"
                      ? "zap"
                      : "code"
                }
              />
              <span
                className="nx-autocomplete-label mono"
                data-file-kind={item.kind === "file" ? classifyFileKind(item.label, { isDir: item.isDir }) : undefined}
              >
                {item.label}
              </span>
              {item.description && (
                <span className="nx-autocomplete-desc muted">{item.description}</span>
              )}
            </button>
          );
        })
      )}
    </div>
  );
});
