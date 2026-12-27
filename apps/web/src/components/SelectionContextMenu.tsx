import { useMemo } from "react";
import { useTranslation } from "react-i18next";
import {
  buildSelectionContextMenuActions,
  extractRegistrableSelection,
  type SelectionSnapshot,
  type SelectionTranslateFn,
} from "../glossary/GlossarySelectionToolbar";
import { copyToClipboard } from "../rich-message/clipboardFormatters";
import { ContextMenu, type ContextMenuItem } from "./ContextMenu";

/** 右クリックメニューから辞書登録できる選択語の最大コードポイント数。 */
const MAX_CONTEXT_MENU_TERM_LENGTH = 32;

/** 右クリック時点で確定した辞書登録候補。 */
export interface SelectionGlossaryCandidate {
  term: string;
  contextExcerpt: string;
  label: string;
}

/**
 * 右クリック時点の選択範囲から辞書登録候補を確定する。タイムライン外の選択、改行・制御文字を含む選択、
 * 1〜32 コードポイントを外れる選択は `null`。
 */
export function captureSelectionGlossary(
  selection: SelectionSnapshot,
  timeline: HTMLElement,
  t: SelectionTranslateFn,
): SelectionGlossaryCandidate | null {
  const options = { container: timeline, maxLength: MAX_CONTEXT_MENU_TERM_LENGTH };
  const extracted = extractRegistrableSelection(selection, options);
  const register = extracted
    ? buildSelectionContextMenuActions(selection, t, options).find((action) => action.id === "register_glossary")
    : undefined;
  return extracted && register ? { term: extracted.term, contextExcerpt: extracted.contextExcerpt, label: register.label } : null;
}

export interface SelectionContextMenuProps {
  x: number;
  y: number;
  /** 右クリック時点の選択テキスト。 */
  text: string;
  /** 右クリック時点で確定した辞書登録候補。`null` ならコピーだけを出す。 */
  glossary: SelectionGlossaryCandidate | null;
  onRegister: () => void;
  onClose: () => void;
}

export function buildSelectionMenuItems(
  text: string,
  glossary: SelectionGlossaryCandidate | null,
  onRegister: (term: string, contextExcerpt: string) => void,
  t: SelectionTranslateFn,
): ContextMenuItem[] {
  const items: ContextMenuItem[] = [
    { id: "copy", label: t("glossarySelection.copySelection"), icon: "copy", onSelect: () => void copyToClipboard(text) },
  ];
  if (glossary) {
    items.push({
      id: "register-glossary", label: glossary.label, icon: "book",
      onSelect: () => onRegister(glossary.term, glossary.contextExcerpt),
    });
  }
  return items;
}

/** 非入力領域で選択テキストを右クリックしたときのアプリ独自メニュー（遅延チャンク）。 */
export default function SelectionContextMenu({ x, y, text, glossary, onRegister, onClose }: SelectionContextMenuProps) {
  const { t } = useTranslation();
  const items = useMemo<ContextMenuItem[]>(
    () => buildSelectionMenuItems(text, glossary, onRegister, t),
    [t, text, glossary, onRegister],
  );
  return <ContextMenu open x={x} y={y} items={items} onClose={onClose} />;
}
