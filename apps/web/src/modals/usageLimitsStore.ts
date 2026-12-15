import { useSyncExternalStore } from "react";
import brand from "virtual:nexum-brand";

/** 目安上限を設定できる定額 CLI の実測枠。daemon の `observed_window_only` 枠の `window_id` と一致する。 */
export type UsageLimitWindow = "5h" | "weekly";

/** プロバイダー ID → 枠 → 目安上限トークン数。未設定の枠は `DEFAULT_LIMIT_TOKENS` を使う。 */
export type UsageLimits = Record<string, Partial<Record<UsageLimitWindow, number>>>;

export const USAGE_LIMITS_KEY = `${brand.cliName}.usageLimits.v1`;
export const USAGE_LIMIT_WINDOWS: UsageLimitWindow[] = ["5h", "weekly"];
export const DEFAULT_LIMIT_TOKENS: Record<UsageLimitWindow, number> = { "5h": 10_000_000, weekly: 100_000_000 };

const listeners = new Set<() => void>();
let cached: UsageLimits = load();

function storage(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

const FORBIDDEN_KEYS = new Set(["__proto__", "constructor", "prototype"]);

function isSafeProviderKey(providerId: string): boolean {
  return providerId.length > 0 && !FORBIDDEN_KEYS.has(providerId);
}

function normalizeLimit(value: unknown): number | null {
  if (typeof value !== "number" || !Number.isFinite(value)) return null;
  const rounded = Math.round(value);
  if (rounded < 1 || rounded > Number.MAX_SAFE_INTEGER) return null;
  return rounded;
}

function load(): UsageLimits {
  try {
    const parsed = JSON.parse(storage()?.getItem(USAGE_LIMITS_KEY) ?? "null") as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const limits: UsageLimits = Object.create(null) as UsageLimits;
    for (const [providerId, windows] of Object.entries(parsed)) {
      if (!isSafeProviderKey(providerId) || !windows || typeof windows !== "object" || Array.isArray(windows)) continue;
      const entry: Partial<Record<UsageLimitWindow, number>> = {};
      for (const id of USAGE_LIMIT_WINDOWS) {
        if (!Object.prototype.hasOwnProperty.call(windows, id)) continue;
        const normalized = normalizeLimit((windows as Record<string, unknown>)[id]);
        if (normalized !== null) entry[id] = normalized;
      }
      if (Object.keys(entry).length > 0) limits[providerId] = entry;
    }
    return limits;
  } catch {
    return Object.create(null) as UsageLimits;
  }
}

function persist(next: UsageLimits): void {
  const safeNext: UsageLimits = Object.create(null) as UsageLimits;
  for (const [key, val] of Object.entries(next)) {
    if (isSafeProviderKey(key) && val) safeNext[key] = val;
  }
  cached = safeNext;
  try {
    const store = storage();
    if (Object.keys(safeNext).length === 0) store?.removeItem(USAGE_LIMITS_KEY);
    else store?.setItem(USAGE_LIMITS_KEY, JSON.stringify(safeNext));
  } catch {
    // 容量超過やプライベートモードではインメモリの値だけを維持する。
  }
  for (const listener of listeners) listener();
}

export function isUsageLimitWindow(windowId: string): windowId is UsageLimitWindow {
  return (USAGE_LIMIT_WINDOWS as string[]).includes(windowId);
}

export function getUsageLimits(): UsageLimits {
  return cached;
}

/** プロバイダー・枠の目安上限トークン数。利用者の設定が無ければ既定値を返す。 */
export function getLimitTokens(providerId: string, windowId: UsageLimitWindow, limits: UsageLimits = cached): number {
  if (!isSafeProviderKey(providerId) || !Object.prototype.hasOwnProperty.call(limits, providerId)) {
    return DEFAULT_LIMIT_TOKENS[windowId];
  }
  const entry = limits[providerId];
  const value = entry && Object.prototype.hasOwnProperty.call(entry, windowId) ? entry[windowId] : undefined;
  return normalizeLimit(value) ?? DEFAULT_LIMIT_TOKENS[windowId];
}

/** 目安上限を保存する。丸め後 1..MAX_SAFE_INTEGER の有限数でない値や予約キーは無視する。 */
export function setLimitTokens(providerId: string, windowId: UsageLimitWindow, value: number): void {
  if (!isSafeProviderKey(providerId)) return;
  const normalized = normalizeLimit(value);
  if (normalized === null) return;
  const existing = Object.prototype.hasOwnProperty.call(cached, providerId) ? cached[providerId] : undefined;
  if (existing?.[windowId] === normalized) return;
  const next: UsageLimits = Object.assign(Object.create(null) as UsageLimits, cached, {
    [providerId]: { ...existing, [windowId]: normalized },
  });
  persist(next);
}

/** `providerId` の目安上限を既定値へ戻す。省略時は全プロバイダーを戻す。 */
export function resetUsageLimits(providerId?: string): void {
  if (providerId === undefined) {
    if (Object.keys(cached).length > 0) persist(Object.create(null) as UsageLimits);
    return;
  }
  if (!isSafeProviderKey(providerId) || !Object.prototype.hasOwnProperty.call(cached, providerId)) return;
  const next: UsageLimits = Object.create(null) as UsageLimits;
  for (const [key, val] of Object.entries(cached)) {
    if (key !== providerId) next[key] = val;
  }
  persist(next);
}

export function resetUsageLimitsForTests(): void {
  cached = load();
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useUsageLimits(): UsageLimits {
  return useSyncExternalStore(subscribe, getUsageLimits, getUsageLimits);
}
