import "./glossary.css";
import type {
  GlossaryCategoryKind,
  GlossaryEntryRecord,
  GlossaryEntrySource,
  GlossaryExplainResult,
  GlossaryScope,
  GlossaryUpsertParams,
} from "@nexum/rpc-types";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type FormEvent } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { Icon } from "../components/icons";
import { useAction } from "../components/useAction";
import { RpcErrorNotice } from "../panels/remoteShared";
import { glossaryLanguage, useGlossaryState, useGlossaryStore, type GlossaryModalTab } from "./glossaryStore";
import type { GlossaryResolver } from "./resolver";
import type { GlossaryResolutionSource, ResolvedGlossarySense } from "./types";

export const GLOSSARY_CATEGORIES: readonly GlossaryCategoryKind[] = [
  "testing",
  "cicd_git",
  "web_network",
  "security",
  "db_storage",
  "os_runtime",
  "architecture",
  "ai_agent",
  "cloud_infra",
  "custom",
];

type TranslateFn = (key: string) => string;

/** カテゴリ表示名を返す（`cloud_infra` は `glossaryV15` キーを利用）。 */
export function glossaryCategoryLabel(t: TranslateFn, category: GlossaryCategoryKind): string {
  return category === "cloud_infra" ? t("glossaryV15.categoryCloudInfra") : t(`glossary.category.${category}`);
}

/** スコープ表示名を返す。 */
export function glossaryScopeLabel(t: TranslateFn, scope: GlossaryScope): string {
  switch (scope) {
    case "global":
      return t("glossaryV15.scopeGlobal");
    case "project":
      return t("glossaryV15.scopeProject");
    case "workspace":
      return t("glossaryV15.scopeWorkspace");
    case "session":
      return t("glossaryV15.scopeSession");
  }
}

/** 解決された出典バッジの表示名を返す。 */
export function glossarySourceLabel(t: TranslateFn, source: GlossaryResolutionSource): string {
  switch (source) {
    case "session_custom":
      return t("glossaryV15.scopeSession");
    case "session_agent_cache":
      return `${t("glossaryV15.scopeSession")} · ${t("glossary.custom.filterAgentCache")}`;
    case "project_custom":
      return t("glossaryV15.scopeProject");
    case "project_agent_cache":
      return `${t("glossaryV15.scopeProject")} · ${t("glossary.custom.filterAgentCache")}`;
    default:
      return t(`glossary.source.${source}`);
  }
}

export interface GlossaryScopeContext {
  workspaceId?: string | null;
  projectId?: string | null;
  sessionId?: string | null;
}

/** 辞書エントリ編集フォームの入力値。`aliases` はカンマ区切りの文字列。 */
export interface GlossaryEntryDraft {
  term: string;
  aliases: string;
  expansion: string;
  summary: string;
  contextNote: string;
  category: GlossaryCategoryKind;
  scope: GlossaryScope;
  source: GlossaryEntrySource;
}

export function draftFromEntry(entry: GlossaryEntryRecord): GlossaryEntryDraft {
  return {
    term: entry.term,
    aliases: entry.aliases.join(", "),
    expansion: entry.expansion ?? "",
    summary: entry.summary,
    contextNote: entry.context_note ?? "",
    category: entry.category,
    scope: entry.scope,
    source: entry.source,
  };
}

export function emptyDraft(term: string, scope: GlossaryScope): GlossaryEntryDraft {
  return { term, aliases: "", expansion: "", summary: "", contextNote: "", category: "custom", scope, source: "manual" };
}

export function upsertParams(
  draft: GlossaryEntryDraft,
  workspaceOrContext: string | null | GlossaryScopeContext,
  base?: GlossaryEntryRecord,
): GlossaryUpsertParams {
  const ctx: GlossaryScopeContext =
    typeof workspaceOrContext === "string" || workspaceOrContext === null
      ? { workspaceId: workspaceOrContext }
      : workspaceOrContext;
  const optional = (value: string) => value.trim() || undefined;
  return {
    scope: draft.scope,
    project_id: draft.scope === "project" ? (ctx.projectId ?? undefined) : undefined,
    workspace_id: draft.scope === "workspace" ? (ctx.workspaceId ?? undefined) : undefined,
    session_id: draft.scope === "session" ? (ctx.sessionId ?? undefined) : undefined,
    term: draft.term.trim(),
    aliases: draft.aliases
      .split(",")
      .map((alias) => alias.trim())
      .filter(Boolean),
    expansion: optional(draft.expansion),
    summary: draft.summary.trim(),
    context_note: optional(draft.contextNote),
    category: draft.category,
    extra_senses: base?.extra_senses ?? [],
    source: draft.source,
  };
}

/** カスタム辞書へ 0 トークンで保存する編集フォーム。ポップオーバーと辞書管理モーダルで共有する。 */
export function GlossaryEntryForm({
  initial,
  workspaceId,
  projectId = null,
  sessionId = null,
  base,
  lockTerm = false,
  onSaved,
  onCancel,
}: {
  initial: GlossaryEntryDraft;
  workspaceId: string | null;
  projectId?: string | null;
  sessionId?: string | null;
  base?: GlossaryEntryRecord;
  lockTerm?: boolean;
  onSaved: (entry: GlossaryEntryRecord) => void;
  onCancel: () => void;
}) {
  const { t } = useTranslation();
  const store = useGlossaryStore();
  const [draft, setDraft] = useState(initial);
  const action = useAction();
  const set = <K extends keyof GlossaryEntryDraft>(key: K, value: GlossaryEntryDraft[K]) =>
    setDraft((prev) => ({ ...prev, [key]: value }));
  const submit = (event: FormEvent) => {
    event.preventDefault();
    void action.run(async () =>
      onSaved(await store.upsert(upsertParams(draft, { workspaceId, projectId, sessionId }, base))),
    );
  };
  return (
    <form className="rpwa-form nx-glossary-form" onSubmit={submit}>
      <label>
        {t("glossary.custom.term")}
        <input
          className="mono"
          value={draft.term}
          required
          readOnly={lockTerm}
          onChange={(e) => set("term", e.target.value)}
        />
      </label>
      <label>
        {t("glossary.custom.aliases")}
        <input value={draft.aliases} onChange={(e) => set("aliases", e.target.value)} />
      </label>
      <label>
        {t("glossary.custom.expansion")}
        <input value={draft.expansion} onChange={(e) => set("expansion", e.target.value)} />
      </label>
      <label>
        {t("glossary.custom.summary")}
        <textarea value={draft.summary} required rows={3} onChange={(e) => set("summary", e.target.value)} />
      </label>
      <label>
        {t("glossary.custom.contextNote")}
        <textarea value={draft.contextNote} rows={2} onChange={(e) => set("contextNote", e.target.value)} />
      </label>
      <div className="nx-glossary-form-row">
        <label>
          {t("glossary.custom.categoryLabel")}
          <select value={draft.category} onChange={(e) => set("category", e.target.value as GlossaryCategoryKind)}>
            {GLOSSARY_CATEGORIES.map((category) => (
              <option key={category} value={category}>
                {glossaryCategoryLabel(t, category)}
              </option>
            ))}
          </select>
        </label>
        <label>
          {t("glossary.custom.scopeLabel")}
          <select value={draft.scope} onChange={(e) => set("scope", e.target.value as GlossaryScope)}>
            <option value="session" disabled={!sessionId}>
              {glossaryScopeLabel(t, "session")}
            </option>
            <option value="workspace" disabled={!workspaceId}>
              {t("glossary.source.workspace_custom")}
            </option>
            <option value="project" disabled={!projectId}>
              {glossaryScopeLabel(t, "project")}
            </option>
            <option value="global">{t("glossary.custom.scopeGlobal")}</option>
          </select>
        </label>
      </div>
      <RpcErrorNotice failure={action.failure} />
      <div className="nx-glossary-actions nx-glossary-form-actions">
        <button type="submit" className="button primary" disabled={action.pending || !draft.term.trim() || !draft.summary.trim()}>
          {t("glossary.custom.saveEntry")}
        </button>
        <button type="button" className="button" onClick={onCancel}>
          {t("glossary.custom.cancel")}
        </button>
      </div>
    </form>
  );
}

const GAP = 8;
const EDGE = 12;
const MOBILE_WIDTH = 768;
const MAX_POPOVER_HEIGHT = 520;
const MIN_POPOVER_HEIGHT = 180;

export interface ViewportMetrics {
  width: number;
  height: number;
  offsetTop?: number;
  offsetLeft?: number;
}

export interface PopoverPosition {
  top: number;
  left: number;
  right?: number;
  width?: number;
  maxHeight: number;
  placement: "top" | "bottom";
  mobile?: boolean;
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

/**
 * アンカー上下の有効余白と `visualViewport` を基準に配置先・動的 `maxHeight` を計算し、
 * 低ビューポート高や編集フォーム展開時でもポップオーバーが画面外へ見切れないよう厳密にクランプする。
 */
export function placePopover(
  anchor: Pick<DOMRect, "top" | "bottom" | "left" | "right">,
  popover: Pick<DOMRect, "width" | "height">,
  viewport: ViewportMetrics | number,
  legacyHeight?: number,
): PopoverPosition {
  const v: ViewportMetrics =
    typeof viewport === "number"
      ? { width: viewport, height: legacyHeight ?? 0, offsetTop: 0, offsetLeft: 0 }
      : viewport;
  const vTop = v.offsetTop ?? 0;
  const vLeft = v.offsetLeft ?? 0;
  const vBottom = vTop + v.height;
  const vRight = vLeft + v.width;
  const usableHeight = Math.max(0, v.height - EDGE * 2);

  const availBelow = Math.max(0, vBottom - EDGE - (anchor.bottom + GAP));
  const availAbove = Math.max(0, anchor.top - GAP - (vTop + EDGE));
  const naturalHeight = popover.height > 0 ? popover.height : MAX_POPOVER_HEIGHT;

  let placement: "top" | "bottom";
  let chosenAvail: number;
  if (naturalHeight <= availBelow) {
    placement = "bottom";
    chosenAvail = availBelow;
  } else if (naturalHeight <= availAbove) {
    placement = "top";
    chosenAvail = availAbove;
  } else {
    placement = availBelow >= availAbove ? "bottom" : "top";
    chosenAvail = Math.max(availBelow, availAbove);
  }

  let maxHeight = Math.min(
    MAX_POPOVER_HEIGHT,
    usableHeight,
    Math.max(Math.min(MIN_POPOVER_HEIGHT, usableHeight), chosenAvail),
  );
  const effectiveHeight = Math.min(naturalHeight, maxHeight);
  const rawTop = placement === "bottom" ? anchor.bottom + GAP : anchor.top - GAP - effectiveHeight;
  const minTop = vTop + EDGE;
  const maxTop = Math.max(minTop, vBottom - EDGE - effectiveHeight);
  const top = Math.max(minTop, Math.min(rawTop, maxTop));
  maxHeight = Math.min(maxHeight, Math.max(0, vBottom - EDGE - top));

  if (v.width < MOBILE_WIDTH) {
    return {
      top,
      left: vLeft + EDGE,
      width: Math.max(0, v.width - EDGE * 2),
      maxHeight,
      placement,
      mobile: true,
    };
  }
  const left = Math.max(vLeft + EDGE, Math.min(anchor.left, vRight - EDGE - popover.width));
  return { top, left, maxHeight, placement };
}

/** 抜粋が `max` 文字に収まるよう、用語を中心に前後を切り出す。 */
function contextExcerpt(text: string, offset: number, length: number, max: number): string {
  let start = Math.max(0, offset + Math.floor(length / 2) - Math.floor(max / 2));
  const end = Math.min(text.length, start + max);
  start = Math.max(0, end - max);
  return text.slice(start, end);
}

function SenseBlock({ sense }: { sense: Pick<ResolvedGlossarySense, "expansion" | "summary" | "contextNote"> }) {
  const { t } = useTranslation();
  return (
    <div className="nx-glossary-sense">
      {sense.expansion && <p className="nx-glossary-expansion">{sense.expansion}</p>}
      {sense.summary && <p>{sense.summary}</p>}
      {sense.contextNote && (
        <div className="nx-glossary-context">
          <span>{t("glossary.popover.contextNote")}</span>
          <p>{sense.contextNote}</p>
        </div>
      )}
    </div>
  );
}

export interface GlossaryPopoverProps {
  anchor: HTMLElement;
  pinned: boolean;
  resolver: GlossaryResolver;
  workspaceId: string;
  projectId?: string | null;
  sessionId?: string | null;
  onPin: () => void;
  onClose: () => void;
  /** ポップオーバーへポインター・フォーカスが入ったとき（離脱猶予の取消）。 */
  onKeep: () => void;
  /** ポップオーバーからポインターが離れたとき。 */
  onLeave: () => void;
  onOpenModal: (tab: GlossaryModalTab, term?: string) => void;
}

/**
 * 略語スパンに追従する解説ポップオーバー。`document.body` へポータル描画する遅延チャンク。
 * 専用エージェントの調査（トークン消費）は調査ボタンの明示クリックでだけ行う。
 */
export default function GlossaryPopover({
  anchor,
  pinned,
  resolver,
  workspaceId,
  projectId = null,
  sessionId = null,
  onPin,
  onClose,
  onKeep,
  onLeave,
  onOpenModal,
}: GlossaryPopoverProps) {
  const { t, i18n } = useTranslation();
  const store = useGlossaryStore();
  const settings = useGlossaryState((s) => s.settings);
  const entries = useGlossaryState((s) => s.entries);
  const term = anchor.dataset.glossaryTerm ?? anchor.textContent ?? "";
  const resolved = useMemo(() => resolver.resolve(term), [resolver, term]);
  // 調査・保存・編集の状態はアンカーごとの `key` で再マウントして分離する。切替前の調査が後から完了・失敗しても、
  // アンマウント済みのインスタンスへの更新として破棄される。
  const [result, setResult] = useState<{ result: GlossaryExplainResult; saved: boolean } | null>(null);
  const [editing, setEditing] = useState(false);
  const explain = useAction();
  const saveResult = useAction();
  const rootRef = useRef<HTMLDivElement>(null);
  const bodyRef = useRef<HTMLDivElement>(null);
  const [position, setPosition] = useState<PopoverPosition | null>(null);

  const place = useCallback(() => {
    const root = rootRef.current;
    if (!root) return;
    if (!anchor.isConnected) {
      onClose();
      return;
    }
    const rect = root.getBoundingClientRect();
    const body = bodyRef.current ?? root.querySelector<HTMLElement>(".nx-glossary-popover-body");
    const overflowY = body ? Math.max(0, body.scrollHeight - body.clientHeight) : 0;
    const next = placePopover(
      anchor.getBoundingClientRect(),
      { width: rect.width, height: rect.height + overflowY },
      readViewportMetrics(),
    );
    setPosition((prev) =>
      prev &&
      prev.top === next.top &&
      prev.left === next.left &&
      prev.right === next.right &&
      prev.width === next.width &&
      prev.maxHeight === next.maxHeight &&
      prev.placement === next.placement &&
      prev.mobile === next.mobile
        ? prev
        : next,
    );
  }, [anchor, onClose]);
  useLayoutEffect(place, [place, result, editing, explain.pending, resolved]);
  useEffect(() => {
    const vv = window.visualViewport;
    window.addEventListener("resize", place);
    window.addEventListener("scroll", place, true);
    vv?.addEventListener("resize", place);
    vv?.addEventListener("scroll", place);
    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(() => place());
      if (rootRef.current) ro.observe(rootRef.current);
      if (bodyRef.current) ro.observe(bodyRef.current);
    }
    return () => {
      window.removeEventListener("resize", place);
      window.removeEventListener("scroll", place, true);
      vv?.removeEventListener("resize", place);
      vv?.removeEventListener("scroll", place);
      ro?.disconnect();
    };
  }, [place]);

  useEffect(() => {
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Node;
      if (rootRef.current?.contains(target) || anchor.contains(target)) return;
      onClose();
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [anchor, onClose]);

  const source: GlossaryResolutionSource = result ? "workspace_agent_cache" : resolved.source;
  const category = result?.result.category ?? resolved.primary?.category;
  const agentReady = settings?.agent_enabled === true && !!settings.driver_id;
  const researchAgain =
    result !== null ||
    resolved.source === "session_agent_cache" ||
    resolved.source === "workspace_agent_cache" ||
    resolved.source === "project_agent_cache";

  const runExplain = () => {
    if (!settings) return;
    onPin();
    void explain.run(async () => {
      const text = anchor.closest(".message-body")?.textContent ?? term;
      const offset = Number(anchor.dataset.glossaryOffset ?? 0);
      const value = await store.explain({
        workspace_id: workspaceId,
        project_id: projectId ?? undefined,
        session_id: sessionId ?? undefined,
        term: resolved.term,
        context_excerpt: contextExcerpt(text, offset, term.length, settings.max_context_chars),
        language: glossaryLanguage(i18n.resolvedLanguage),
        force_refresh: researchAgain,
      });
      setResult({ result: value, saved: value.saved_entry !== undefined });
    });
  };

  const primaryEntry = resolved.primary?.entryId
    ? entries.find((entry) => entry.entry_id === resolved.primary?.entryId)
    : undefined;
  // 調査結果の保存先（このワークスペース辞書）に既にある同じ用語。別表記・追加の意味・カテゴリを引き継ぐ。
  const workspaceEntry = result
    ? entries.find(
        (entry) =>
          entry.scope === "workspace" && entry.workspace_id === workspaceId && entry.term_key === result.result.term_key,
      )
    : undefined;

  const saveExplained = () => {
    if (!result) return;
    const { result: value } = result;
    void saveResult.run(async () => {
      await store.upsert({
        scope: "workspace",
        workspace_id: workspaceId,
        term: workspaceEntry?.term ?? value.term,
        aliases: workspaceEntry?.aliases ?? [],
        expansion: value.expansion,
        summary: value.summary,
        context_note: value.context_note,
        category: workspaceEntry?.category ?? value.category,
        extra_senses: workspaceEntry?.extra_senses ?? [],
        // 手動登録・インポート済みの定義を AI キャッシュへ格下げすると、以後の自動キャッシュで上書きされてしまう。
        source: workspaceEntry && workspaceEntry.source !== "agent_cache" ? "manual" : "agent_cache",
      });
      setResult({ ...result, saved: true });
    });
  };

  const formInitial = (): GlossaryEntryDraft => {
    if (result) {
      return {
        ...(workspaceEntry ? draftFromEntry(workspaceEntry) : emptyDraft(resolved.term, "workspace")),
        expansion: result.result.expansion ?? "",
        summary: result.result.summary,
        contextNote: result.result.context_note ?? "",
        category: workspaceEntry?.category ?? result.result.category,
        source: "manual",
      };
    }
    if (primaryEntry) return { ...draftFromEntry(primaryEntry), source: "manual" };
    const primary = resolved.primary;
    return {
      ...emptyDraft(resolved.term, "workspace"),
      expansion: primary?.expansion ?? "",
      summary: primary?.summary ?? "",
      category: primary?.category ?? "custom",
    };
  };

  const style = position
    ? {
        top: position.top,
        left: position.left,
        right: position.right,
        width: position.width,
        maxHeight: position.maxHeight,
      }
    : { top: 0, left: 0, visibility: "hidden" as const };

  return createPortal(
    <div
      ref={rootRef}
      className="nx-glossary-popover"
      data-glossary-popover-root=""
      data-placement={position?.placement ?? "bottom"}
      data-mobile={position?.mobile ? "" : undefined}
      data-pinned={pinned}
      role="dialog"
      aria-label={t("glossary.popover.label", { term: resolved.term })}
      style={style}
      onPointerEnter={onKeep}
      onPointerLeave={onLeave}
      onFocus={onKeep}
    >
      <header className="nx-glossary-popover-header">
        <span className="nx-glossary-popover-term mono">{resolved.term}</span>
        {category && <span className="nx-glossary-tag">{glossaryCategoryLabel(t, category)}</span>}
        <span className="nx-glossary-badge" data-source={source}>
          {glossarySourceLabel(t, source)}
        </span>
        <span className="nx-glossary-spacer" />
        <button
          type="button"
          className="icon-button ghost"
          aria-label={t("glossary.tabs.settings")}
          title={t("glossary.tabs.settings")}
          onClick={() => onOpenModal("settings")}
        >
          <Icon name="settings" />
        </button>
        <button type="button" className="icon-button ghost" aria-label={t("glossary.popover.close")} onClick={onClose}>
          <Icon name="x" />
        </button>
      </header>

      <div ref={bodyRef} className="nx-glossary-popover-body">
        {result ? (
          <>
            <SenseBlock
              sense={{
                expansion: result.result.expansion,
                summary: result.result.summary,
                contextNote: result.result.context_note,
              }}
            />
            {result.result.input_tokens !== undefined && result.result.output_tokens !== undefined && (
              <p className="nx-glossary-usage mono">
                {t("glossary.popover.tokenUsage", {
                  input: result.result.input_tokens,
                  output: result.result.output_tokens,
                  ms: result.result.duration_ms,
                })}
              </p>
            )}
            {result.saved && <p className="nx-glossary-note">{t("glossary.popover.cachedNotice")}</p>}
          </>
        ) : resolved.primary ? (
          <SenseBlock sense={resolved.primary} />
        ) : (
          <p className="nx-glossary-muted">{t("glossary.popover.unregisteredSummary")}</p>
        )}

        {!result && resolved.alternativeSenses.length > 0 && (
          <section className="nx-glossary-others">
            <h4>{t("glossary.popover.otherSenses")}</h4>
            <ol>
              {resolved.alternativeSenses.map((sense, index) => (
                <li key={index}>
                  {sense.expansion && <strong>{sense.expansion}</strong>}
                  {sense.expansion && sense.summary && " — "}
                  {sense.summary}
                </li>
              ))}
            </ol>
          </section>
        )}

        {explain.pending && (
          <p className="nx-glossary-muted" role="status">
            {t("glossary.popover.explaining")}
          </p>
        )}
        <RpcErrorNotice failure={explain.failure ?? saveResult.failure} />

        {editing ? (
          <GlossaryEntryForm
            initial={formInitial()}
            workspaceId={workspaceId}
            projectId={projectId}
            sessionId={sessionId}
            base={result ? workspaceEntry : primaryEntry}
            lockTerm
            onSaved={() => setEditing(false)}
            onCancel={() => setEditing(false)}
          />
        ) : (
          <footer className="nx-glossary-actions">
            {agentReady ? (
              <button type="button" className="button primary" disabled={explain.pending} onClick={runExplain}>
                {t(researchAgain ? "glossary.popover.reExplainWithAgent" : "glossary.popover.explainWithAgent")}
              </button>
            ) : (
              <button type="button" className="button" onClick={() => onOpenModal("settings")}>
                {t("glossary.popover.configureAgent")}
              </button>
            )}
            {result && !result.saved && (
              <button type="button" className="button" disabled={saveResult.pending} onClick={saveExplained}>
                {t("glossary.popover.saveToWorkspace")}
              </button>
            )}
            <button
              type="button"
              className="button"
              onClick={() => {
                onPin();
                setEditing(true);
              }}
            >
              {t("glossary.popover.editEntry")}
            </button>
            <button type="button" className="button" onClick={() => onOpenModal("custom", resolved.term)}>
              <Icon name="book" />
              {t("glossary.popover.manageDictionary")}
            </button>
          </footer>
        )}
      </div>
    </div>,
    document.body,
  );
}
