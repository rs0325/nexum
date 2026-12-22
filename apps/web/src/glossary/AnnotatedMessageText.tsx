import "./glossary.css";
import {
  useCallback,
  useDeferredValue,
  useEffect,
  useMemo,
  useRef,
  useState,
  type FocusEvent,
  type KeyboardEvent,
  type MouseEvent,
  type PointerEvent,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import type { SessionTimeline, TurnView } from "../core-store";
import { annotateMessageText, createGlossaryTermMatcher, MAX_ANNOTATIONS_PER_PART, type GlossaryTermMatcher } from "./annotator";
import { extractConversationTerms } from "./extractor";
import { glossaryLanguage, useGlossaryState, useGlossaryStore } from "./glossaryStore";
import { createGlossaryResolver, type GlossaryResolver } from "./resolver";
import type { ExtractedConversationTerm } from "./types";

/** 1 セッション分の注釈に使う解決器と一致索引。注釈が無効なときは `null` を渡す。 */
export interface GlossaryAnnotation {
  resolver: GlossaryResolver;
  matcher: GlossaryTermMatcher;
  highlightUnknownAcronyms: boolean;
}

const NO_TERMS: readonly ExtractedConversationTerm[] = [];
const turnTerms = new WeakMap<TurnView, readonly ExtractedConversationTerm[]>();

/**
 * 完了済みターンのユーザー入力・アシスタント出力から会話内定義を抽出する。`TurnView` 単位でキャッシュするため、
 * 新しいターンが完了したときだけ抽出が走る。実行中ターンは完了まで対象外とし、ストリーミング中に解決器を
 * 作り直して過去ターンを再注釈しないようにする。
 */
export function conversationTerms(timeline: SessionTimeline | undefined): readonly ExtractedConversationTerm[] {
  if (!timeline) return NO_TERMS;
  const terms: ExtractedConversationTerm[] = [];
  for (const item of timeline.items) {
    if (item.type !== "turn") continue;
    const turn = timeline.turns[item.turnId];
    if (!turn || turn.running) continue;
    let extracted = turnTerms.get(turn);
    if (!extracted) {
      const texts = [
        turn.userMessage ?? "",
        ...turn.parts.flatMap((part) => (part.kind === "text" || part.kind === "user" ? [part.text] : [])),
      ];
      extracted = texts.flatMap((text) => (text ? extractConversationTerms(text) : []));
      turnTerms.set(turn, extracted);
    }
    terms.push(...extracted);
  }
  return terms.length > 0 ? terms : NO_TERMS;
}

const sameTerms = (a: readonly ExtractedConversationTerm[], b: readonly ExtractedConversationTerm[]): boolean =>
  a === b ||
  (a.length === b.length && a.every((term, i) => term.termKey === b[i].termKey && term.definition === b[i].definition));

/**
 * セッションの注釈設定を作る。略語ストアの設定・辞書を読み込み、注釈が有効なら内蔵辞書の遅延チャンクも読み込む。
 * 会話内定義が変わらない間は同じ値を返し、ストリーミング中の過去ターンの再描画を避ける。
 */
export function useSessionGlossary(
  workspaceId: string | undefined,
  timeline: SessionTimeline | undefined,
  context?: { projectId?: string | null; sessionId?: string | null },
): GlossaryAnnotation | null {
  const { i18n } = useTranslation();
  const store = useGlossaryStore();
  const settings = useGlossaryState((s) => s.settings);
  const entries = useGlossaryState((s) => s.entries);
  const builtin = useGlossaryState((s) => s.builtin);
  const enabled = settings?.annotations_enabled === true;
  const extract = settings?.auto_extract_conversation === true;
  const highlightUnknownAcronyms = settings?.highlight_unknown_acronyms === true;
  const language = glossaryLanguage(i18n.resolvedLanguage);
  const projectId = context?.projectId ?? null;
  const sessionId = context?.sessionId ?? null;
  useEffect(() => {
    void store.ensureSettings();
  }, [store]);
  useEffect(() => {
    if (workspaceId || projectId || sessionId) {
      void store.setContext({ workspaceId: workspaceId ?? null, projectId, sessionId });
    }
  }, [store, workspaceId, projectId, sessionId]);
  useEffect(() => {
    // 内蔵辞書を読めなくてもカスタム辞書・会話内定義だけで注釈を続ける。
    if (enabled) store.ensureBuiltin().catch(() => {});
  }, [store, enabled]);

  const deferredTimeline = useDeferredValue(timeline, undefined);
  const previousTerms = useRef(NO_TERMS);
  const terms = useMemo(() => {
    const next = enabled && extract ? conversationTerms(deferredTimeline) : NO_TERMS;
    return sameTerms(previousTerms.current, next) ? previousTerms.current : next;
  }, [enabled, extract, deferredTimeline]);
  previousTerms.current = terms;

  const annotation = useMemo(() => {
    if (!enabled) return null;
    const resolver = createGlossaryResolver({
      entries,
      conversationTerms: terms,
      builtinIndex: builtin?.index ?? null,
      language,
    });
    return { resolver, matcher: createGlossaryTermMatcher(resolver.surfaces()), highlightUnknownAcronyms };
  }, [enabled, entries, terms, builtin, language, highlightUnknownAcronyms]);

  // 初回フレームでは本文を先に描画し、略語ハイライトを低優先度レンダーへ遅延させる。
  return useDeferredValue(annotation, null);
}

const TERM_SELECTOR = ".nx-glossary-term";
const HOVER_OPEN_MS = 140;
const LEAVE_GRACE_MS = 180;

/** 本文の描画ごとに作り、表セルを含む全断片で上限を共有する。 */
export function createInlineAnnotator(annotation: GlossaryAnnotation) {
  let remaining = MAX_ANNOTATIONS_PER_PART;
  return (text: string) => {
    if (!remaining || !/[a-z0-9]/i.test(text)) return text;
    const nodes = renderSegments(text, 0, annotation, remaining);
    if (nodes.length === 1 && typeof nodes[0] === "string") return text;
    for (const node of nodes) if (typeof node !== "string") remaining--;
    return <span className="message-body">{nodes}</span>;
  };
}

function renderSegments(text: string, offset: number, annotation: GlossaryAnnotation, remaining?: number): ReactNode[] {
  return annotateMessageText(text, annotation, remaining).map((segment) => {
    if (segment.kind === "text") return segment.text;
    const start = offset + segment.start;
    const source = segment.registered ? annotation.resolver.resolve(segment.text).source : "unregistered_candidate";
    return (
      <span
        key={start}
        className="nx-glossary-term"
        data-glossary-term={segment.text}
        data-glossary-source={source}
        data-glossary-offset={start}
        tabIndex={0}
        role="button"
        aria-haspopup="dialog"
      >
        {segment.text}
      </span>
    );
  });
}

const FENCE_LINE = /^ {0,3}(`{3,}|~{3,})(.*)$/s;

/**
 * 行頭（最大 3 空白インデント）のフェンスを `[フェンス文字, 長さ, 残りが空白だけか]` で返す。
 * annotator.ts と同じく CommonMark に従い、バッククォートのフェンスは info string に `` ` `` を含まない。
 */
function readFenceLine(line: string): [string, number, boolean] | null {
  const match = FENCE_LINE.exec(line);
  if (!match || (match[1][0] === "`" && match[2].includes("`"))) return null;
  return [match[1][0], match[1].length, match[2].trim() === ""];
}

/** 閉じたフェンスの外にある最後の空行区切りの位置。そこまでを確定段落として扱う。 */
function settledBoundary(text: string): number {
  let boundary = 0;
  let open: [string, number] | null = null;
  let lineStart = 0;
  while (lineStart < text.length) {
    const nl = text.indexOf("\n", lineStart);
    const lineEnd = nl < 0 ? text.length : nl;
    const fence = readFenceLine(text.slice(lineStart, lineEnd));
    if (open) {
      if (fence && fence[0] === open[0] && fence[1] >= open[1] && fence[2]) open = null;
    } else if (fence) open = [fence[0], fence[1]];
    else if (lineEnd === lineStart && lineStart > 0) boundary = lineStart;
    if (nl < 0) break;
    lineStart = nl + 1;
  }
  return boundary;
}

/**
 * アシスタント出力の 1 テキストパートを、略語スパンを含む純 React 要素で描画する（HTML として解釈しない）。
 *
 * ストリーミング中（`running`）は `useDeferredValue` で描画を遅らせ、確定段落の注釈結果を使い回して
 * 最終段落だけを注釈し直す。完了後は確定テキストを即座に描画する。
 */
export function AnnotatedMessageText({
  text,
  running,
  annotation,
  projectId: _projectId,
  sessionId: _sessionId,
  inline = false,
}: {
  text: string;
  running: boolean;
  annotation: GlossaryAnnotation | null;
  projectId?: string | null;
  sessionId?: string | null;
  /** リッチプレビューの段落・表セル内など、ブロック要素を置けない位置では `span` で描画する。 */
  inline?: boolean;
}) {
  const deferred = useDeferredValue(text);
  const shown = running ? deferred : text;
  const boundary = running && annotation ? settledBoundary(shown) : 0;
  const settled = shown.slice(0, boundary);
  const settledNodes = useMemo(
    () => (annotation && settled ? renderSegments(settled, 0, annotation) : []),
    [settled, annotation],
  );
  const tail = shown.slice(boundary);
  const tailNodes = useMemo(
    () => (annotation ? renderSegments(tail, boundary, annotation) : []),
    [tail, boundary, annotation],
  );
  if (!annotation) return inline ? text : <div className="message-body">{text}</div>;
  // 略語の前後抜粋（GlossaryPopover）は最寄りの `.message-body` を基準にオフセットを数える。
  if (inline) {
    return (
      <span className="message-body">
        {settledNodes}
        {tailNodes}
      </span>
    );
  }
  return (
    <div className="message-body">
      {settledNodes}
      {tailNodes}
    </div>
  );
}

export interface ActiveGlossaryAnchor {
  element: HTMLElement;
  pinned: boolean;
  /** 開いたアンカーごとに変わる識別子。ポップオーバーの `key` に使い、別アンカーへ調査状態を持ち越さない。 */
  key: number;
}

let anchorSeq = 0;

function activate(prev: ActiveGlossaryAnchor | null, element: HTMLElement, pinned: boolean): ActiveGlossaryAnchor {
  if (prev?.element !== element) return { element, pinned, key: (anchorSeq += 1) };
  return prev.pinned === pinned ? prev : { ...prev, pinned };
}

/**
 * タイムライン全体の略語スパンを 1 箇所のイベント委譲で扱う。ホバーは 140ms で開き、離脱後 180ms の猶予内に
 * ポップオーバーへ移れば閉じない。クリック・Enter・Space・タッチ操作では固定表示で開く。
 */
export function useGlossaryAnchor() {
  const [active, setActive] = useState<ActiveGlossaryAnchor | null>(null);
  const openTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const closeTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const pinnedRef = useRef(false);
  pinnedRef.current = active?.pinned ?? false;

  const clearTimers = useCallback(() => {
    if (openTimer.current) clearTimeout(openTimer.current);
    if (closeTimer.current) clearTimeout(closeTimer.current);
    openTimer.current = closeTimer.current = null;
  }, []);
  useEffect(() => clearTimers, [clearTimers]);

  const open = useCallback(
    (element: HTMLElement, pinned: boolean) => {
      clearTimers();
      setActive((prev) => activate(prev, element, pinned));
    },
    [clearTimers],
  );
  const close = useCallback(() => {
    clearTimers();
    setActive(null);
  }, [clearTimers]);
  const keep = useCallback(() => {
    if (closeTimer.current) clearTimeout(closeTimer.current);
    closeTimer.current = null;
  }, []);
  const scheduleClose = useCallback(() => {
    if (openTimer.current) clearTimeout(openTimer.current);
    openTimer.current = null;
    if (pinnedRef.current || closeTimer.current) return;
    closeTimer.current = setTimeout(() => {
      closeTimer.current = null;
      setActive((prev) => (prev?.pinned ? prev : null));
    }, LEAVE_GRACE_MS);
  }, []);
  const pin = useCallback(() => {
    keep();
    setActive((prev) => (prev && !prev.pinned ? { ...prev, pinned: true } : prev));
  }, [keep]);

  const termOf = (target: EventTarget | null): HTMLElement | null =>
    target instanceof Element ? target.closest<HTMLElement>(TERM_SELECTOR) : null;

  const handlers = {
    onPointerOver: (event: PointerEvent) => {
      const term = termOf(event.target);
      if (!term || event.pointerType === "touch") return;
      keep();
      if (active?.element === term) return;
      if (openTimer.current) clearTimeout(openTimer.current);
      openTimer.current = setTimeout(() => {
        openTimer.current = null;
        setActive((prev) => (prev?.pinned ? prev : activate(prev, term, false)));
      }, HOVER_OPEN_MS);
    },
    onPointerOut: (event: PointerEvent) => {
      const term = termOf(event.target);
      if (!term || term.contains(event.relatedTarget as Node | null)) return;
      scheduleClose();
    },
    onFocus: (event: FocusEvent) => {
      const term = termOf(event.target);
      if (term && !pinnedRef.current) open(term, false);
    },
    onBlur: (event: FocusEvent) => {
      if (termOf(event.target)) scheduleClose();
    },
    onClick: (event: MouseEvent) => {
      const term = termOf(event.target);
      if (term) open(term, true);
    },
    onKeyDown: (event: KeyboardEvent) => {
      const term = termOf(event.target);
      if (!term || (event.key !== "Enter" && event.key !== " ")) return;
      event.preventDefault();
      open(term, true);
    },
  };

  return { active, handlers, close, keep, scheduleClose, pin };
}
