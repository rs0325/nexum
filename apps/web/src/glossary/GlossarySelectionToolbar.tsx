import "./glossary.css";
import type { GlossaryEntryRecord, GlossaryScope } from "@nexum/rpc-types";
import { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import {
  GlossaryEntryForm,
  emptyDraft,
  placePopover,
  type PopoverPosition,
  type ViewportMetrics,
} from "./GlossaryPopover";

export const MAX_REGISTRABLE_SELECTION_LENGTH = 80;
const MAX_PILL_DISPLAY_LENGTH = 24;
const CONTEXT_EXCERPT_LIMIT = 160;
const TOOLBAR_GAP = 8;
const VIEWPORT_EDGE = 12;
const DEFAULT_TOOLBAR_WIDTH = 220;
const DEFAULT_TOOLBAR_HEIGHT = 34;

export interface RegistrableSelection {
  term: string;
  rect: DOMRect;
  contextExcerpt: string;
}

export interface SelectionToolbarPosition {
  top: number;
  left: number;
  placement: "top" | "bottom";
}

export interface SelectionContextMenuAction {
  id: "copy" | "register_glossary";
  label: string;
  term: string;
}

/** 抽出に使う `Selection` の部分集合。右クリック時点の範囲を複製した固定値も渡せる。 */
export type SelectionSnapshot = Pick<Selection, "isCollapsed" | "rangeCount" | "getRangeAt" | "toString">;

export interface ExtractSelectionOptions {
  /** 指定時は選択範囲の始端・終端がこのコンテナ内に収まる場合のみ抽出する。 */
  container?: HTMLElement | null;
  /** 許容する最大文字数（コードポイント数）。既定は 80 文字。 */
  maxLength?: number;
}

const CONTROL_OR_NEWLINE = /[\u0000-\u001f\u007f]/;

/**
 * 選択テキストを辞書登録候補として正規化する。
 * 改行・制御文字を含む文字列、空白のみ、または `1..=maxLength` コードポイント外の文字列は `null` を返す。
 */
export function normalizeRegistrableTerm(
  raw: string,
  maxLength: number = MAX_REGISTRABLE_SELECTION_LENGTH,
): string | null {
  if (!raw || CONTROL_OR_NEWLINE.test(raw)) return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const length = Array.from(trimmed).length;
  if (length < 1 || length > maxLength) return null;
  return trimmed;
}

function truncateLabel(term: string, max: number = MAX_PILL_DISPLAY_LENGTH): string {
  const chars = Array.from(term);
  if (chars.length <= max) return term;
  return `${chars.slice(0, max).join("")}…`;
}

function elementFromNode(node: Node | null): HTMLElement | null {
  if (!node) return null;
  if (node.nodeType === 1) return node as HTMLElement;
  return node.parentElement;
}

function isEditableOrToolbarNode(node: Node | null): boolean {
  const el = elementFromNode(node);
  if (!el) return false;
  return Boolean(
    el.closest(
      'input, textarea, [contenteditable="true"], [data-glossary-selection-toolbar], [data-glossary-selection-popover]',
    ),
  );
}

function extractContextExcerpt(range: Range, term: string, container?: HTMLElement | null): string {
  const host =
    elementFromNode(range.commonAncestorContainer)?.closest<HTMLElement>(".message-body") ??
    container ??
    elementFromNode(range.commonAncestorContainer);
  const text = host?.textContent?.replace(/\s+/g, " ").trim() ?? "";
  if (!text) return term;
  const index = text.indexOf(term);
  if (index < 0) return text.slice(0, CONTEXT_EXCERPT_LIMIT);
  let start = Math.max(0, index + Math.floor(term.length / 2) - Math.floor(CONTEXT_EXCERPT_LIMIT / 2));
  const end = Math.min(text.length, start + CONTEXT_EXCERPT_LIMIT);
  start = Math.max(0, end - CONTEXT_EXCERPT_LIMIT);
  return text.slice(start, end);
}

function readRangeRect(range: Range): DOMRect | null {
  const rect = range.getBoundingClientRect();
  if (rect && (rect.width > 0 || rect.height > 0)) return rect;
  const first = range.getClientRects?.()[0];
  if (first && (first.width > 0 || first.height > 0)) return first;
  return null;
}

/**
 * `window.getSelection()` から辞書登録可能な選択範囲を安全に抽出する純粋ヘルパー。
 * フローティング選択ツールバーおよびグローバル右クリックメニューの両方から再利用できる。
 */
export function extractRegistrableSelection(
  selection: SelectionSnapshot | null | undefined,
  options?: ExtractSelectionOptions,
): RegistrableSelection | null {
  if (!selection || selection.isCollapsed || selection.rangeCount === 0) return null;
  const range = selection.getRangeAt(0);
  if (!range) return null;
  const container = options?.container ?? null;
  if (container && (!container.contains(range.startContainer) || !container.contains(range.endContainer))) {
    return null;
  }
  if (
    isEditableOrToolbarNode(range.startContainer) ||
    isEditableOrToolbarNode(range.endContainer) ||
    isEditableOrToolbarNode(range.commonAncestorContainer)
  ) {
    return null;
  }
  const term = normalizeRegistrableTerm(selection.toString(), options?.maxLength);
  if (!term) return null;
  const rect = readRangeRect(range);
  if (!rect) return null;
  return {
    term,
    rect,
    contextExcerpt: extractContextExcerpt(range, term, container),
  };
}

/**
 * 選択範囲の直上（上端に余裕がない場合は直下）にフローティングピルを配置し、
 * `visualViewport` 内へ厳密にクランプする。
 */
export function placeSelectionToolbar(
  anchor: Pick<DOMRect, "top" | "bottom" | "left" | "right" | "width">,
  toolbar: Pick<DOMRect, "width" | "height">,
  viewport: ViewportMetrics,
): SelectionToolbarPosition {
  const vTop = viewport.offsetTop ?? 0;
  const vLeft = viewport.offsetLeft ?? 0;
  const vBottom = vTop + viewport.height;
  const vRight = vLeft + viewport.width;

  const width = toolbar.width > 0 ? toolbar.width : DEFAULT_TOOLBAR_WIDTH;
  const height = toolbar.height > 0 ? toolbar.height : DEFAULT_TOOLBAR_HEIGHT;

  const aboveTop = anchor.top - TOOLBAR_GAP - height;
  const belowTop = anchor.bottom + TOOLBAR_GAP;
  const fitsAbove = aboveTop >= vTop + VIEWPORT_EDGE;
  const placement: "top" | "bottom" = fitsAbove ? "top" : "bottom";

  const rawTop = placement === "top" ? aboveTop : belowTop;
  const minTop = vTop + VIEWPORT_EDGE;
  const maxTop = Math.max(minTop, vBottom - VIEWPORT_EDGE - height);
  const top = Math.max(minTop, Math.min(rawTop, maxTop));

  const centeredLeft = anchor.left + anchor.width / 2 - width / 2;
  const minLeft = vLeft + VIEWPORT_EDGE;
  const maxLeft = Math.max(minLeft, vRight - VIEWPORT_EDGE - width);
  const left = Math.max(minLeft, Math.min(centeredLeft, maxLeft));

  return { top, left, placement };
}

export interface SelectionTranslateFn {
  (key: string): string;
  (key: string, options: Record<string, string>): string;
}

/**
 * グローバル右クリックメニューから再利用する、選択テキスト向けメニュー項目生成ヘルパー。
 */
export function buildSelectionContextMenuActions(
  selection: SelectionSnapshot | null | undefined,
  t: SelectionTranslateFn,
  options?: ExtractSelectionOptions,
): SelectionContextMenuAction[] {
  const extracted = extractRegistrableSelection(selection, options);
  if (!extracted) return [];
  return [
    {
      id: "copy",
      label: t("glossarySelection.copySelection"),
      term: extracted.term,
    },
    {
      id: "register_glossary",
      label: t("glossarySelection.registerMenu", { term: truncateLabel(extracted.term) }),
      term: extracted.term,
    },
  ];
}

function readViewportMetrics(): ViewportMetrics {
  const vv = typeof window !== "undefined" ? window.visualViewport : null;
  if (vv && vv.width > 0 && vv.height > 0) {
    return {
      width: vv.width,
      height: vv.height,
      offsetTop: vv.offsetTop,
      offsetLeft: vv.offsetLeft,
    };
  }
  return {
    width: window.innerWidth,
    height: window.innerHeight,
    offsetTop: 0,
    offsetLeft: 0,
  };
}

function defaultScopeFor(context: {
  workspaceId?: string | null;
  projectId?: string | null;
  sessionId?: string | null;
}): GlossaryScope {
  if (context.workspaceId) return "workspace";
  if (context.sessionId) return "session";
  if (context.projectId) return "project";
  return "global";
}

export interface GlossarySelectionToolbarProps {
  /** ドラッグ選択を監視するメッセージ本文コンテナの ref。 */
  containerRef: RefObject<HTMLElement | null>;
  /** 選択ツールバーの有効/無効（既定 `true`）。 */
  enabled?: boolean;
  workspaceId?: string | null;
  projectId?: string | null;
  sessionId?: string | null;
  /**
   * クリック時に外部の登録フォーム・設定モーダルへ委譲するコールバック。
   * 未指定時は内蔵の 4 スコープ登録フォーム（`session` / `workspace` / `project` / `global`）をその場で開く。
   */
  onRegisterRequest?: (term: string, contextExcerpt: string) => void;
  /** 内蔵フォームで登録が完了したときの通知コールバック。 */
  onSaved?: (entry: GlossaryEntryRecord) => void;
}

/**
 * メッセージ本文コンテナ内のドラッグ選択範囲直上にコンパクトな「辞書に登録」ピルを表示する。
 * クリックで選択語を初期値 `term` に設定した 4 スコープ登録フォームを起動する。
 */
export function GlossarySelectionToolbar({
  containerRef,
  enabled = true,
  workspaceId = null,
  projectId = null,
  sessionId = null,
  onRegisterRequest,
  onSaved,
}: GlossarySelectionToolbarProps) {
  const { t } = useTranslation();
  const [selection, setSelection] = useState<RegistrableSelection | null>(null);
  const [formTarget, setFormTarget] = useState<RegistrableSelection | null>(null);
  const [pillPosition, setPillPosition] = useState<SelectionToolbarPosition | null>(null);
  const [formPosition, setFormPosition] = useState<PopoverPosition | null>(null);

  const pillRef = useRef<HTMLDivElement>(null);
  const formRef = useRef<HTMLDivElement>(null);

  const syncSelection = useCallback(() => {
    if (!enabled || formTarget !== null) return;
    const container = containerRef.current;
    if (!container) {
      setSelection(null);
      return;
    }
    const next = extractRegistrableSelection(window.getSelection(), { container });
    setSelection(next);
  }, [containerRef, enabled, formTarget]);

  useEffect(() => {
    if (!enabled) {
      setSelection(null);
      setFormTarget(null);
      return;
    }
    const onSelectionEvent = () => syncSelection();
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (target && (pillRef.current?.contains(target) || formRef.current?.contains(target))) {
        return;
      }
      setSelection(null);
      setFormTarget(null);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setSelection(null);
        setFormTarget(null);
      }
    };
    document.addEventListener("mouseup", onSelectionEvent);
    document.addEventListener("keyup", onSelectionEvent);
    document.addEventListener("selectionchange", onSelectionEvent);
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mouseup", onSelectionEvent);
      document.removeEventListener("keyup", onSelectionEvent);
      document.removeEventListener("selectionchange", onSelectionEvent);
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [enabled, syncSelection]);

  const placePill = useCallback(() => {
    if (!selection) {
      setPillPosition(null);
      return;
    }
    const rect = pillRef.current?.getBoundingClientRect() ?? {
      width: DEFAULT_TOOLBAR_WIDTH,
      height: DEFAULT_TOOLBAR_HEIGHT,
    };
    setPillPosition(placeSelectionToolbar(selection.rect, rect, readViewportMetrics()));
  }, [selection]);

  useLayoutEffect(placePill, [placePill]);

  const placeForm = useCallback(() => {
    if (!formTarget) {
      setFormPosition(null);
      return;
    }
    const rect = formRef.current?.getBoundingClientRect() ?? { width: 360, height: 420 };
    setFormPosition(placePopover(formTarget.rect, rect, readViewportMetrics()));
  }, [formTarget]);

  useLayoutEffect(placeForm, [placeForm]);

  useEffect(() => {
    if (!selection && !formTarget) return;
    const onViewportChange = () => {
      if (formTarget) {
        placeForm();
      } else {
        syncSelection();
        placePill();
      }
    };
    const vv = window.visualViewport;
    window.addEventListener("resize", onViewportChange);
    window.addEventListener("scroll", onViewportChange, true);
    vv?.addEventListener("resize", onViewportChange);
    vv?.addEventListener("scroll", onViewportChange);
    return () => {
      window.removeEventListener("resize", onViewportChange);
      window.removeEventListener("scroll", onViewportChange, true);
      vv?.removeEventListener("resize", onViewportChange);
      vv?.removeEventListener("scroll", onViewportChange);
    };
  }, [formTarget, placeForm, placePill, selection, syncSelection]);

  const handleRegisterClick = () => {
    if (!selection) return;
    const target = selection;
    setSelection(null);
    if (onRegisterRequest) {
      onRegisterRequest(target.term, target.contextExcerpt);
      return;
    }
    setFormTarget(target);
  };

  if (typeof document === "undefined") return null;

  if (formTarget) {
    const style = formPosition
      ? {
          top: formPosition.top,
          left: formPosition.left,
          right: formPosition.right,
          width: formPosition.width,
          maxHeight: formPosition.maxHeight,
        }
      : { top: 0, left: 0, visibility: "hidden" as const };
    const initialDraft = emptyDraft(formTarget.term, defaultScopeFor({ workspaceId, projectId, sessionId }));
    return createPortal(
      <div
        ref={formRef}
        className="nx-glossary-popover nx-glossary-selection-popover"
        data-glossary-selection-popover=""
        data-placement={formPosition?.placement ?? "bottom"}
        role="dialog"
        aria-label={t("glossarySelection.registerPill", { term: formTarget.term })}
        style={style}
      >
        <header className="nx-glossary-popover-header">
          <span className="nx-glossary-popover-term mono">{formTarget.term}</span>
          <span className="nx-glossary-spacer" />
          <button
            type="button"
            className="icon-button ghost"
            aria-label={t("glossary.popover.close")}
            onClick={() => setFormTarget(null)}
          >
            <Icon name="x" />
          </button>
        </header>
        <div className="nx-glossary-popover-body">
          <GlossaryEntryForm
            initial={initialDraft}
            workspaceId={workspaceId}
            projectId={projectId}
            sessionId={sessionId}
            onSaved={(entry) => {
              onSaved?.(entry);
              setFormTarget(null);
            }}
            onCancel={() => setFormTarget(null)}
          />
        </div>
      </div>,
      document.body,
    );
  }

  if (!selection) return null;

  const fullLabel = t("glossarySelection.registerPill", { term: selection.term });
  const compactLabel = t("glossarySelection.registerPill", { term: truncateLabel(selection.term) });
  const pillStyle = pillPosition
    ? { top: pillPosition.top, left: pillPosition.left }
    : { top: 0, left: 0, visibility: "hidden" as const };

  return createPortal(
    <div
      ref={pillRef}
      className="nx-glossary-selection-toolbar"
      data-glossary-selection-toolbar=""
      data-placement={pillPosition?.placement ?? "top"}
      role="toolbar"
      aria-label={fullLabel}
      style={pillStyle}
    >
      <button
        type="button"
        className="nx-glossary-selection-pill"
        title={fullLabel}
        aria-label={fullLabel}
        onMouseDown={(event) => event.preventDefault()}
        onClick={handleRegisterClick}
      >
        <Icon name="book" />
        <span>{compactLabel}</span>
      </button>
    </div>,
    document.body,
  );
}

export default GlossarySelectionToolbar;
