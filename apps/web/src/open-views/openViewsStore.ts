import { useSyncExternalStore } from "react";
import type { IntegratedBrowserSource } from "../browser/IntegratedBrowserModal";
import type { FileLinkTarget } from "../file-viewer/fileLinkParser";
import type { SessionLinkScope } from "../views/dockTypes";

export const MAX_OPEN_VIEWS = 24;

export type OpenViewEntry =
  | {
      id: string;
      kind: "file";
      title: string;
      subtitle: string;
      target: FileLinkTarget;
      scope: SessionLinkScope;
      openedAtMs: number;
    }
  | {
      id: string;
      kind: "browser";
      title: string;
      subtitle: string;
      source: IntegratedBrowserSource;
      currentUrl?: string;
      openedAtMs: number;
    };

export interface OpenViewsState {
  views: OpenViewEntry[];
  /** 現在モーダルで前面表示中のビュー ID（`null` ならモーダル非表示）。 */
  activeViewId: string | null;
  /** `true` のときモーダルオーバーレイを隠し、全ビュー状態を保持したままワークベンチ作業へ戻る。 */
  minimized: boolean;
}

const INITIAL_STATE: OpenViewsState = {
  views: [],
  activeViewId: null,
  minimized: false,
};

let state: OpenViewsState = INITIAL_STATE;
let nextBrowserSeq = 1;
const listeners = new Set<() => void>();

function emit(next: OpenViewsState): void {
  state = next;
  for (const listener of listeners) {
    listener();
  }
}

function normalizePathKey(rawPath: string): string {
  return rawPath.replace(/\\/g, "/").replace(/\/+/g, "/").trim();
}

function fileBaseName(rawPath: string): string {
  const normalized = normalizePathKey(rawPath).replace(/\/+$/, "");
  const idx = normalized.lastIndexOf("/");
  return idx >= 0 ? normalized.slice(idx + 1) || normalized : normalized || "file";
}

function browserTitleFromUrl(url: string): string {
  try {
    const parsed = new URL(url);
    return parsed.host || url;
  } catch {
    return url || "browser";
  }
}

function makeFileViewId(sessionId: string, normalizedPath: string): string {
  return `file:${sessionId}:${normalizedPath}`;
}

function makeLocalHtmlViewId(workspaceId: string, sessionId: string | undefined, normalizedPath: string): string {
  return `browser:local_html:${workspaceId}:${sessionId ?? ""}:${normalizedPath}`;
}

function enforceMaxViews(views: OpenViewEntry[], keepId: string): OpenViewEntry[] {
  if (views.length <= MAX_OPEN_VIEWS) return views;
  const next = [...views];
  while (next.length > MAX_OPEN_VIEWS) {
    let evictIndex = -1;
    let oldestMs = Number.POSITIVE_INFINITY;
    for (let i = 0; i < next.length; i += 1) {
      const entry = next[i];
      if (entry.id === keepId) continue;
      if (entry.openedAtMs < oldestMs) {
        oldestMs = entry.openedAtMs;
        evictIndex = i;
      }
    }
    if (evictIndex < 0) break;
    next.splice(evictIndex, 1);
  }
  return next;
}

export function getOpenViewsState(): OpenViewsState {
  return state;
}

export function subscribeOpenViews(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useOpenViewsStore(): OpenViewsState {
  return useSyncExternalStore(subscribeOpenViews, getOpenViewsState, getOpenViewsState);
}

/**
 * ファイルビューを開く。同一 `(sessionId, path)` が既に開かれていれば行ジャンプ情報・スコープを更新して前面復帰する。
 */
export function openFileView(target: FileLinkTarget, scope: SessionLinkScope): string {
  const normalizedPath = normalizePathKey(target.path);
  const id = makeFileViewId(scope.sessionId ?? scope.workspaceId, normalizedPath);
  const now = Date.now();
  const title = fileBaseName(normalizedPath);
  const subtitle = normalizedPath;
  const nextEntry: OpenViewEntry = {
    id,
    kind: "file",
    title,
    subtitle,
    target: { ...target, path: normalizedPath },
    scope: { ...scope },
    openedAtMs: now,
  };

  const existingIdx = state.views.findIndex((view) => view.id === id);
  const nextViews =
    existingIdx >= 0
      ? state.views.map((view, idx) => (idx === existingIdx ? nextEntry : view))
      : enforceMaxViews([...state.views, nextEntry], id);

  emit({
    views: nextViews,
    activeViewId: id,
    minimized: false,
  });
  return id;
}

/**
 * 統合ブラウザービューを開く。`opts.newTab` が `true` でない限り同一 URL / ローカル HTML ビューを再利用する。
 */
export function openBrowserView(source: IntegratedBrowserSource, opts?: { newTab?: boolean }): string {
  const now = Date.now();
  const forceNew = opts?.newTab === true;

  if (source.kind === "local_html") {
    const normalizedPath = normalizePathKey(source.path);
    const baseId = makeLocalHtmlViewId(source.workspaceId, source.sessionId, normalizedPath);
    const existingIdx = forceNew ? -1 : state.views.findIndex((view) => view.id === baseId);
    const id = forceNew ? `browser:${nextBrowserSeq++}` : baseId;
    const nextEntry: OpenViewEntry = {
      id,
      kind: "browser",
      title: fileBaseName(normalizedPath),
      subtitle: normalizedPath,
      source: { ...source, path: normalizedPath },
      openedAtMs: now,
    };
    const nextViews =
      existingIdx >= 0
        ? state.views.map((view, idx) => (idx === existingIdx ? nextEntry : view))
        : enforceMaxViews([...state.views, nextEntry], id);
    emit({
      views: nextViews,
      activeViewId: id,
      minimized: false,
    });
    return id;
  }

  const trimmedUrl = source.url.trim();
  const existingIdx = forceNew
    ? -1
    : state.views.findIndex(
        (view) =>
          view.kind === "browser" &&
          view.source.kind === "url" &&
          (view.currentUrl === trimmedUrl || view.source.url === trimmedUrl),
      );

  if (existingIdx >= 0) {
    const existing = state.views[existingIdx];
    const updated: OpenViewEntry =
      existing.kind === "browser"
        ? {
            ...existing,
            title: browserTitleFromUrl(trimmedUrl),
            subtitle: trimmedUrl,
            currentUrl: trimmedUrl,
            openedAtMs: now,
          }
        : existing;
    emit({
      views: state.views.map((view, idx) => (idx === existingIdx ? updated : view)),
      activeViewId: existing.id,
      minimized: false,
    });
    return existing.id;
  }

  const id = `browser:${nextBrowserSeq++}`;
  const nextEntry: OpenViewEntry = {
    id,
    kind: "browser",
    title: browserTitleFromUrl(trimmedUrl),
    subtitle: trimmedUrl,
    source: { kind: "url", url: trimmedUrl },
    currentUrl: trimmedUrl,
    openedAtMs: now,
  };
  emit({
    views: enforceMaxViews([...state.views, nextEntry], id),
    activeViewId: id,
    minimized: false,
  });
  return id;
}

/** 統合ブラウザーのナビゲーション結果（現在 URL・タイトル・サブタイトル）を同期する。 */
export function updateBrowserViewMeta(
  id: string,
  meta: { currentUrl?: string; title?: string; subtitle?: string },
): void {
  const idx = state.views.findIndex((view) => view.id === id && view.kind === "browser");
  if (idx < 0) return;
  const target = state.views[idx];
  if (target.kind !== "browser") return;
  const nextUrl = meta.currentUrl ?? target.currentUrl;
  const nextTitle = meta.title ?? (meta.currentUrl ? browserTitleFromUrl(meta.currentUrl) : target.title);
  const nextSubtitle = meta.subtitle ?? (meta.currentUrl ?? target.subtitle);
  if (nextUrl === target.currentUrl && nextTitle === target.title && nextSubtitle === target.subtitle) {
    return;
  }
  const updated: OpenViewEntry = {
    ...target,
    currentUrl: nextUrl,
    title: nextTitle,
    subtitle: nextSubtitle,
  };
  emit({
    ...state,
    views: state.views.map((view, i) => (i === idx ? updated : view)),
  });
}

/** 全ビュー状態を保持したままモーダルオーバーレイを最小化する。 */
export function minimizeViews(): void {
  if (state.views.length === 0 || state.minimized) return;
  emit({
    ...state,
    minimized: true,
  });
}

/** 最小化状態からモーダルオーバーレイを前面復帰する。 */
export function restoreViews(viewId?: string): void {
  if (state.views.length === 0) return;
  const targetId =
    viewId && state.views.some((view) => view.id === viewId)
      ? viewId
      : state.activeViewId && state.views.some((view) => view.id === state.activeViewId)
        ? state.activeViewId
        : state.views[state.views.length - 1].id;
  if (!state.minimized && state.activeViewId === targetId) return;
  emit({
    ...state,
    activeViewId: targetId,
    minimized: false,
  });
}

/** 指定 ID のビューを前面表示へ切り替える。 */
export function activateView(id: string): void {
  if (!state.views.some((view) => view.id === id)) return;
  if (!state.minimized && state.activeViewId === id) return;
  emit({
    ...state,
    activeViewId: id,
    minimized: false,
  });
}

/** 指定 ID のビューを閉じる。アクティブビューだった場合は隣接ビューへ自動遷移する。 */
export function closeView(id: string): void {
  const idx = state.views.findIndex((view) => view.id === id);
  if (idx < 0) return;
  const nextViews = state.views.filter((view) => view.id !== id);
  if (nextViews.length === 0) {
    emit(INITIAL_STATE);
    return;
  }
  let nextActiveId = state.activeViewId;
  if (state.activeViewId === id) {
    const fallbackIdx = Math.min(idx, nextViews.length - 1);
    nextActiveId = nextViews[fallbackIdx].id;
  }
  emit({
    views: nextViews,
    activeViewId: nextActiveId,
    minimized: state.minimized,
  });
}

/** すべての開いているビューを一括閉鎖する。 */
export function closeAllViews(): void {
  if (state.views.length === 0 && state.activeViewId === null && !state.minimized) return;
  emit(INITIAL_STATE);
}

/** テスト用リセット。 */
export function resetOpenViews(): void {
  nextBrowserSeq = 1;
  emit(INITIAL_STATE);
}
