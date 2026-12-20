import { useSyncExternalStore } from "react";
import brand from "virtual:nexum-brand";

export type RightPaneSection =
  | "openViews"
  | "worktrees"
  | "terminals"
  | "subagents"
  | "pastAgents"
  | "milestones"
  | "issues"
  | "quotaNotes";

/** 左右ペインの開閉・折りたたみセクションの表示設定。`collapsed` に無いセクションは既定値に従う。 */
export interface RightPanePrefs {
  leftOpen: boolean;
  rightOpen: boolean;
  collapsed: Partial<Record<RightPaneSection, boolean>>;
}

export const LEFT_PANE_OPEN_KEY = `${brand.cliName}.leftPaneOpen`;
export const RIGHT_PANE_OPEN_KEY = `${brand.cliName}.rightPaneOpen`;
export const RIGHT_PANE_PREFS_KEY = `${brand.cliName}.rightPanePrefs.v1`;

const DEFAULT_COLLAPSED: Partial<Record<RightPaneSection, boolean>> = { pastAgents: true, quotaNotes: true };

const listeners = new Set<() => void>();
let cached: RightPanePrefs = load();

function getSafeStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage ?? null;
  } catch {
    return null;
  }
}

function readItem(storage: Storage | null, key: string): string | null {
  try {
    return storage?.getItem(key) ?? null;
  } catch {
    return null;
  }
}

function readBool(storage: Storage | null, key: string, fallback: boolean): boolean {
  const raw = readItem(storage, key);
  return raw === "true" ? true : raw === "false" ? false : fallback;
}

function load(): RightPanePrefs {
  const storage = getSafeStorage();
  let collapsed: Partial<Record<RightPaneSection, boolean>> = {};
  try {
    const parsed = JSON.parse(readItem(storage, RIGHT_PANE_PREFS_KEY) ?? "null") as Partial<RightPanePrefs> | null;
    if (parsed && typeof parsed === "object") {
      if (parsed.collapsed && typeof parsed.collapsed === "object") {
        collapsed = Object.fromEntries(
          Object.entries(parsed.collapsed).filter(
            ([key, value]) => key !== "pastAgents" && typeof value === "boolean",
          ),
        );
      }
    }
  } catch {
    // 破損した JSON は既定値で上書きする。
  }
  return {
    leftOpen: readBool(storage, LEFT_PANE_OPEN_KEY, true),
    rightOpen: readBool(storage, RIGHT_PANE_OPEN_KEY, false),
    collapsed,
  };
}

function persist(next: RightPanePrefs): void {
  const persistedCollapsed = Object.fromEntries(
    Object.entries(next.collapsed).filter(([key]) => key !== "pastAgents"),
  );
  cached = { ...next, collapsed: persistedCollapsed };
  const storage = getSafeStorage();
  try {
    storage?.setItem(LEFT_PANE_OPEN_KEY, String(cached.leftOpen));
    storage?.setItem(RIGHT_PANE_OPEN_KEY, String(cached.rightOpen));
    storage?.setItem(RIGHT_PANE_PREFS_KEY, JSON.stringify({ collapsed: persistedCollapsed }));
  } catch {
    // 容量超過やプライベートモードではインメモリの値だけを維持する。
  }
  for (const listener of listeners) listener();
}

export function getRightPanePrefs(): RightPanePrefs {
  return cached;
}

export function setLeftPaneOpen(leftOpen: boolean): void {
  if (cached.leftOpen !== leftOpen) persist({ ...cached, leftOpen });
}

export function setRightPaneOpen(rightOpen: boolean): void {
  if (cached.rightOpen !== rightOpen) persist({ ...cached, rightOpen });
}

export function toggleLeftPane(): void {
  setLeftPaneOpen(!cached.leftOpen);
}

export function toggleRightPane(): void {
  setRightPaneOpen(!cached.rightOpen);
}

export function isSectionCollapsed(prefs: RightPanePrefs, section: RightPaneSection): boolean {
  return prefs.collapsed[section] ?? DEFAULT_COLLAPSED[section] ?? false;
}

export function setSectionCollapsed(section: RightPaneSection, value: boolean): void {
  if (isSectionCollapsed(cached, section) === value) return;
  persist({ ...cached, collapsed: { ...cached.collapsed, [section]: value } });
}

export function resetRightPanePrefsForTests(): void {
  cached = load();
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useRightPanePrefs(): RightPanePrefs {
  return useSyncExternalStore(subscribe, getRightPanePrefs, getRightPanePrefs);
}
